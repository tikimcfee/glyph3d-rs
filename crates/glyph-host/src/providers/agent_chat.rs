//! Native `glyph-ui` Agent Chat / Transcript [`SurfaceProvider`] backed by `fleet-client`'s
//! zero-poll `stream.sock` transcript follower.
//!
//! Renders structured human/peer/assistant Markdown conversation blocks, collapsible `Task`/`Sys`
//! cards and categorized tool groups with block-anchored smooth expand/collapse animation,
//! `All`/`Talk`/`Fleet`/`Sys` + tool category filter chips, search bar, drag text selection +
//! one-click `Copy` chips, floating `↓ Jump to latest` pill, quiet `Waiting` terminal cue, and a
//! resizable multiline reply composer into a cached `Arc<UiDrawList>` drawn natively via
//! `WindowContent::Ui`.

use std::borrow::Cow;
use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use std::sync::{Arc, OnceLock};
use std::time::Instant;

use fleet_client::{
    classify_prompt_origin, extract_human_source_and_body, is_sys_notice_subtype,
    parse_peer_sender, summarize_notice_subtype, summarize_system_prompt, system_prompt_badge,
    FoldEntry, FoldEntryKind, FoldToolCategory, FoldToolStatus, PromptOriginClass, TranscriptFold,
    TranscriptFollowState, TranscriptFollower, TranscriptTarget, Wake,
};
use glyph_port::{
    CompositorMessage, ContentKind, Modifiers, MouseButton, SurfaceInput, SurfaceMessage,
    SurfaceMeta, SurfaceProvider,
};
use glyph_ui::{
    build_agent_chat_view_cached, display_width, parse_chat_link_hit, AgentChatModel, ChatBlock,
    ChatBlockKind, ChatComposerGeom, ChatFilterChip, ChatLineJoin, ChatMarkdownCache,
    ChatPromptRole, ChatSelectableLine, ChatTextPos, ChatTextSelection, ChatToolCategory,
    ChatToolItem, ChatToolStatus, MultilineTextInput, ScrollAnchor, ScrollState, ScrollbarGeom,
    ScrollbarMetrics, TextInputState, ThemeTokens, UiDrawList, CHAT_COMPOSER_HIT_ID,
    CHAT_COMPOSER_RESIZE_HIT_ID, CHAT_COPY_BLOCK_HIT_PREFIX, CHAT_COPY_CALL_HIT_PREFIX,
    CHAT_COPY_CODE_HIT_PREFIX, CHAT_FILTER_HIT_PREFIX, CHAT_JUMP_LATEST_HIT_ID,
    CHAT_JUMP_TERMINAL_HIT_ID, CHAT_LINK_HIT_PREFIX, CHAT_LOAD_OLDER_HIT_ID, CHAT_RETRY_HIT_ID,
    CHAT_SCROLLBAR_HIT_ID, CHAT_SEARCH_CLEAR_HIT_ID, CHAT_SEARCH_HIT_ID, CHAT_SEND_HIT_ID,
    CHAT_TOGGLE_BLOCK_HIT_PREFIX, CHAT_TOGGLE_CALL_HIT_PREFIX,
};
use glyph_wm::{ConfigureSerial, SurfaceId};

/// Quiet status banner shown when the bound agent is waiting on an interactive harness prompt.
pub const WAITING_PROMPT_HINT: &str = "Waiting on prompt — press Mod+Z to answer in terminal";

const DEFAULT_CHAT_SIZE: (f32, f32) = (800.0, 600.0);
const DEFAULT_STATUS_COLOR: [f32; 4] = [0.46, 0.64, 0.88, 1.0];
/// Exponential ease-out rate (1/s) for collapsible block/call reveal animations (~150 ms settle).
const EXPAND_EASE_RATE: f32 = 24.0;
/// Reveal snap epsilon so animations settle cleanly to 0 Hz idle.
const REVEAL_SNAP_EPS: f32 = 0.005;
/// Duration (seconds) that a clicked `Copy` chip shows `Copied ✓` before reverting.
const COPIED_FLASH_SECS: f32 = 1.2;
/// Maximum elapsed milliseconds between clicks in a double/triple-click streak.
const MULTI_CLICK_WINDOW_MS: u128 = 450;
/// Maximum pointer travel (logical px) allowed between clicks in a multi-click streak.
const MULTI_CLICK_RADIUS_PX: f32 = 6.0;
/// Minimum user-dragged composer height (logical px).
const COMPOSER_MIN_OVERRIDE_H: f32 = 46.0;
/// Distance from live bottom (logical px) within which the user is treated as caught up.
const LIVE_BOTTOM_EPS_PX: f32 = 24.0;
/// Minimum/maximum logical font size (px) for per-pane Agent Chat zoom (`Mod+=`/`-`/`0`).
const CHAT_MIN_FONT_PX: f32 = 10.0;
const CHAT_MAX_FONT_PX: f32 = 22.0;

/// Scroll distance above live bottom (logical px) at which the floating `↓ Latest` pill shows.
const JUMP_LATEST_THRESHOLD_PX: f32 = 64.0;

/// OS cursor shape requested by an [`AgentChatProvider`] at a surface-local pointer position.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum ChatCursorHint {
    #[default]
    Default,
    Pointer,
    Text,
    NsResize,
}

/// Identity binding an [`AgentChatProvider`] to a live local or remote fleet agent (or session).
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct AgentChatBinding {
    pub agent_name: String,
    /// `None` for local host; `Some(host)` for remote `NAME@HOST` agents.
    pub host: Option<String>,
    pub harness: String,
    pub session_id: String,
}

impl AgentChatBinding {
    /// Convert this binding into a [`TranscriptTarget`] for [`TranscriptFollower::start`].
    #[must_use]
    pub fn transcript_target(&self) -> TranscriptTarget {
        if !self.agent_name.is_empty() {
            TranscriptTarget::Agent {
                name: self.agent_name.clone(),
                host: self.host.clone(),
            }
        } else {
            TranscriptTarget::Session {
                session_id: self.session_id.clone(),
                host: self.host.clone(),
            }
        }
    }
}

/// Host-side side-effect requested by user interaction inside an [`AgentChatProvider`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum AgentChatCommand {
    /// Send a composed reply message to the bound agent via `fleet-client` `OP_SEND`.
    SendMessage {
        agent: String,
        host: Option<String>,
        text: String,
    },
    /// Flip back to the companion terminal in the same Z-stack (e.g. clicking the `Waiting` cue).
    JumpToTerminal,
    /// Open a clicked file path or URL via Stage's standard link router.
    OpenLink(String),
    /// Copy explicit text to the host OS clipboard (and nested Wayland seat).
    CopyText(String),
    /// Copy completed pointer text selection to `PRIMARY` on Linux (clipboard on non-Linux).
    CopyPrimary(String),
    /// Request an asynchronous clipboard paste into this chat surface (e.g. plain `Ctrl+V` on Linux).
    RequestPaste,
}

/// One toggle chip identifier in the multi-select Agent Chat filter bar.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ChatFilterAction {
    /// Reset every filter category back to enabled.
    All,
    /// Direct human prompts + assistant replies + short notices.
    Talk,
    /// Peer-agent / subagent messages.
    Fleet,
    /// Harness / background task / reconciler / compaction / local-command system items.
    Sys,
    /// Thinking / reasoning blocks (including redacted thinking pills).
    Think,
    /// Master toggle controlling all tool categories together.
    AllTools,
    /// One specific tool call category.
    Tool(ChatToolCategory),
}

impl ChatFilterAction {
    fn parse(raw: &str) -> Option<Self> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "all" => Some(Self::All),
            "talk" => Some(Self::Talk),
            "fleet" => Some(Self::Fleet),
            "sys" => Some(Self::Sys),
            "think" => Some(Self::Think),
            "tools" => Some(Self::AllTools),
            "read" => Some(Self::Tool(ChatToolCategory::Read)),
            "edit" => Some(Self::Tool(ChatToolCategory::Edit)),
            "write" => Some(Self::Tool(ChatToolCategory::Write)),
            "command" => Some(Self::Tool(ChatToolCategory::Command)),
            "search" => Some(Self::Tool(ChatToolCategory::Search)),
            "agent" => Some(Self::Tool(ChatToolCategory::Agent)),
            "web" => Some(Self::Tool(ChatToolCategory::Web)),
            "other" => Some(Self::Tool(ChatToolCategory::Other)),
            _ => None,
        }
    }

    const fn category_id(cat: ChatToolCategory) -> &'static str {
        match cat {
            ChatToolCategory::Read => "read",
            ChatToolCategory::Edit => "edit",
            ChatToolCategory::Write => "write",
            ChatToolCategory::Command => "command",
            ChatToolCategory::Search => "search",
            ChatToolCategory::Agent => "agent",
            ChatToolCategory::Web => "web",
            ChatToolCategory::Other => "other",
        }
    }
}

/// Independent multi-select toggle state for Agent Chat filter chips (defaults to all enabled).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct ChatFilterSet {
    talk: bool,
    fleet: bool,
    sys: bool,
    think: bool,
    tools: [bool; ChatToolCategory::ALL.len()],
}

impl Default for ChatFilterSet {
    fn default() -> Self {
        Self::all()
    }
}

impl ChatFilterSet {
    const fn all() -> Self {
        Self {
            talk: true,
            fleet: true,
            sys: true,
            think: true,
            tools: [true; ChatToolCategory::ALL.len()],
        }
    }

    const fn none() -> Self {
        Self {
            talk: false,
            fleet: false,
            sys: false,
            think: false,
            tools: [false; ChatToolCategory::ALL.len()],
        }
    }

    const fn tool_index(cat: ChatToolCategory) -> usize {
        match cat {
            ChatToolCategory::Read => 0,
            ChatToolCategory::Edit => 1,
            ChatToolCategory::Write => 2,
            ChatToolCategory::Command => 3,
            ChatToolCategory::Search => 4,
            ChatToolCategory::Agent => 5,
            ChatToolCategory::Web => 6,
            ChatToolCategory::Other => 7,
        }
    }

    fn tool_enabled(&self, cat: ChatToolCategory) -> bool {
        self.tools[Self::tool_index(cat)]
    }

    fn is_all_on(&self) -> bool {
        self.talk && self.fleet && self.sys && self.think && self.tools.iter().all(|&on| on)
    }

    fn any_tool_on(&self) -> bool {
        self.tools.iter().any(|&on| on)
    }

    fn solo_state(action: ChatFilterAction) -> Self {
        let mut s = Self::none();
        match action {
            ChatFilterAction::All => return Self::all(),
            ChatFilterAction::Talk => s.talk = true,
            ChatFilterAction::Fleet => s.fleet = true,
            ChatFilterAction::Sys => s.sys = true,
            ChatFilterAction::Think => s.think = true,
            ChatFilterAction::AllTools => s.tools = [true; ChatToolCategory::ALL.len()],
            ChatFilterAction::Tool(cat) => s.tools[Self::tool_index(cat)] = true,
        }
        s
    }

    /// Apply a filter chip click: plain click toggles that chip independently (`All` re-enables
    /// everything; `Tools` toggles all tool categories based on `present_tools` — matching the
    /// exact active predicate displayed on the `Tools` chip); `Shift+Click` solos that chip (and
    /// clicking again while soloed restores `All`). Returns `true` when state changed.
    fn apply_click(
        &mut self,
        action: ChatFilterAction,
        solo: bool,
        present_tools: [bool; ChatToolCategory::ALL.len()],
    ) -> bool {
        let before = *self;
        if solo {
            let target = Self::solo_state(action);
            if *self == target {
                *self = Self::all();
            } else {
                *self = target;
            }
            return *self != before;
        }
        match action {
            ChatFilterAction::All => *self = Self::all(),
            ChatFilterAction::Talk => self.talk = !self.talk,
            ChatFilterAction::Fleet => self.fleet = !self.fleet,
            ChatFilterAction::Sys => self.sys = !self.sys,
            ChatFilterAction::Think => self.think = !self.think,
            ChatFilterAction::AllTools => {
                let any_present = present_tools.iter().any(|&p| p);
                let currently_on = if any_present {
                    present_tools
                        .iter()
                        .zip(&self.tools)
                        .any(|(&present, &enabled)| present && enabled)
                } else {
                    self.any_tool_on()
                };
                let next = !currently_on;
                self.tools = [next; ChatToolCategory::ALL.len()];
            }
            ChatFilterAction::Tool(cat) => {
                let idx = Self::tool_index(cat);
                self.tools[idx] = !self.tools[idx];
            }
        }
        *self != before
    }

    fn matches_entry(&self, entry: &FoldEntry) -> bool {
        match &entry.kind {
            FoldEntryKind::UserPrompt { text, origin } => {
                match classify_prompt_origin(origin.as_deref(), text) {
                    PromptOriginClass::Human => self.talk,
                    PromptOriginClass::Peer => self.fleet,
                    PromptOriginClass::TaskNotification | PromptOriginClass::System => self.sys,
                }
            }
            FoldEntryKind::AssistantText { .. } => self.talk,
            FoldEntryKind::Notice { subtype, .. } => {
                if is_sys_notice_subtype(subtype.as_deref()) {
                    self.sys
                } else {
                    self.talk
                }
            }
            FoldEntryKind::Thinking { .. } => self.think,
            FoldEntryKind::ToolGroup { category, calls } => {
                if calls.is_empty() {
                    self.tool_enabled(map_tool_category(*category))
                } else {
                    calls
                        .iter()
                        .any(|c| self.tool_enabled(map_tool_category(c.category)))
                }
            }
        }
    }
}

/// Layout geometry retained from the last [`build_agent_chat_view`] pass without duplicating the
/// rendered [`UiDrawList`].
#[derive(Clone, Copy, Debug, Default)]
struct ChatLayoutGeom {
    content_height: f32,
    viewport_height: f32,
    list_rect: [f32; 4],
    composer_rect: [f32; 4],
}

/// Backing transcript fold source: live background [`TranscriptFollower`], offline placeholder,
/// or an in-memory injected fold in unit tests.
enum FoldSource {
    Live(TranscriptFollower),
    Offline,
    #[cfg(test)]
    Test {
        state: TranscriptFollowState,
        loading_older: bool,
        older_requests: usize,
        retry_requests: usize,
        fold: Box<TranscriptFold>,
    },
}

impl FoldSource {
    fn empty_fold() -> &'static TranscriptFold {
        static EMPTY: OnceLock<TranscriptFold> = OnceLock::new();
        EMPTY.get_or_init(TranscriptFold::new)
    }

    fn meta_snapshot(&self) -> (u64, TranscriptFollowState, bool) {
        match self {
            Self::Live(follower) => {
                let (state, loading) = follower.status();
                (follower.generation(), state, loading)
            }
            Self::Offline => (0, TranscriptFollowState::Ended, false),
            #[cfg(test)]
            Self::Test {
                state,
                loading_older,
                fold,
                ..
            } => (fold.generation, state.clone(), *loading_older),
        }
    }

    fn with_fold<R>(
        &self,
        f: impl FnOnce(&TranscriptFollowState, bool, &TranscriptFold) -> R,
    ) -> R {
        match self {
            Self::Live(follower) => follower.with_fold(f),
            Self::Offline => f(&TranscriptFollowState::Ended, false, Self::empty_fold()),
            #[cfg(test)]
            Self::Test {
                state,
                loading_older,
                fold,
                ..
            } => f(state, *loading_older, fold),
        }
    }

    fn request_older_page(&mut self) {
        match self {
            Self::Live(follower) => follower.request_older_page(),
            Self::Offline => {}
            #[cfg(test)]
            Self::Test {
                loading_older,
                older_requests,
                fold,
                ..
            } => {
                if fold.has_more_history && !*loading_older {
                    *older_requests += 1;
                    *loading_older = true;
                }
            }
        }
    }

    fn stop(&mut self) {
        if let Self::Live(follower) = self {
            follower.stop();
        }
    }
}

/// Projected blocks, filter chips, and fold metadata extracted from a [`TranscriptFold`].
struct ProjectedChat {
    blocks: Vec<ChatBlock>,
    filters: Vec<ChatFilterChip>,
    search_matches: usize,
    has_older_history: bool,
    loading_older: bool,
    connection_label: String,
    fold_harness: String,
    fold_gen: u64,
    follow_state: TranscriptFollowState,
    first_block_id: Option<u64>,
    tail_block_id: Option<u64>,
}

const fn map_tool_category(cat: FoldToolCategory) -> ChatToolCategory {
    match cat {
        FoldToolCategory::Read => ChatToolCategory::Read,
        FoldToolCategory::Edit => ChatToolCategory::Edit,
        FoldToolCategory::Write => ChatToolCategory::Write,
        FoldToolCategory::Command => ChatToolCategory::Command,
        FoldToolCategory::Search => ChatToolCategory::Search,
        FoldToolCategory::Agent => ChatToolCategory::Agent,
        FoldToolCategory::Web => ChatToolCategory::Web,
        FoldToolCategory::Other => ChatToolCategory::Other,
    }
}

const fn map_tool_status(status: FoldToolStatus) -> ChatToolStatus {
    match status {
        FoldToolStatus::Running => ChatToolStatus::Running,
        FoldToolStatus::Ok => ChatToolStatus::Ok,
        FoldToolStatus::Error => ChatToolStatus::Error,
        FoldToolStatus::Abandoned => ChatToolStatus::Abandoned,
    }
}

fn connection_label_for(state: &TranscriptFollowState, offline: bool) -> Cow<'_, str> {
    if offline {
        return Cow::Borrowed("Offline");
    }
    match state {
        TranscriptFollowState::Connecting => Cow::Borrowed("Connecting…"),
        TranscriptFollowState::Live => Cow::Borrowed("Live"),
        TranscriptFollowState::Reconnecting => Cow::Borrowed("Reconnecting…"),
        TranscriptFollowState::Ended => Cow::Borrowed("Ended"),
        TranscriptFollowState::Error(msg) if msg.trim().is_empty() => Cow::Borrowed("Disconnected"),
        TranscriptFollowState::Error(msg) => Cow::Borrowed(msg.as_str()),
    }
}

fn contains_case_insensitive(haystack: &str, needle_lower: &str) -> bool {
    if needle_lower.is_empty() {
        return true;
    }
    if haystack.is_ascii() && needle_lower.is_ascii() {
        let h = haystack.as_bytes();
        let n = needle_lower.as_bytes();
        return n.len() <= h.len()
            && h.windows(n.len())
                .any(|w| w.iter().zip(n).all(|(&a, &b)| a.to_ascii_lowercase() == b));
    }
    haystack.to_lowercase().contains(needle_lower)
}

fn block_matches_search(block: &ChatBlock, query_lower: &str) -> bool {
    match &block.kind {
        ChatBlockKind::User {
            text, origin, role, ..
        } => {
            contains_case_insensitive(text, query_lower)
                || origin
                    .as_deref()
                    .is_some_and(|o| contains_case_insensitive(o, query_lower))
                || match role {
                    ChatPromptRole::Human => false,
                    ChatPromptRole::Peer { sender } => sender
                        .as_deref()
                        .is_some_and(|s| contains_case_insensitive(s, query_lower)),
                    ChatPromptRole::TaskNotification { summary }
                    | ChatPromptRole::System { summary, .. } => {
                        contains_case_insensitive(summary, query_lower)
                    }
                }
        }
        ChatBlockKind::Assistant { text }
        | ChatBlockKind::Thinking { text, .. }
        | ChatBlockKind::Notice { text } => contains_case_insensitive(text, query_lower),
        ChatBlockKind::ToolGroup { calls, .. } => calls.iter().any(|c| {
            contains_case_insensitive(&c.name, query_lower)
                || contains_case_insensitive(&c.target, query_lower)
                || contains_case_insensitive(&c.detail, query_lower)
                || c.output
                    .as_deref()
                    .is_some_and(|o| contains_case_insensitive(o, query_lower))
        }),
    }
}

fn present_tool_mask(entries: &[FoldEntry]) -> [bool; ChatToolCategory::ALL.len()] {
    let mut present = [false; ChatToolCategory::ALL.len()];
    for entry in entries {
        if let FoldEntryKind::ToolGroup { category, calls } = &entry.kind {
            if calls.is_empty() {
                present[ChatFilterSet::tool_index(map_tool_category(*category))] = true;
            } else {
                for call in calls {
                    present[ChatFilterSet::tool_index(map_tool_category(call.category))] = true;
                }
            }
        }
    }
    present
}

fn build_filter_chips(entries: &[FoldEntry], active: ChatFilterSet) -> Vec<ChatFilterChip> {
    let mut talk_count = 0usize;
    let mut fleet_count = 0usize;
    let mut sys_count = 0usize;
    let mut think_count = 0usize;
    let mut cat_counts = [0usize; ChatToolCategory::ALL.len()];

    for entry in entries {
        match &entry.kind {
            FoldEntryKind::UserPrompt { text, origin } => {
                match classify_prompt_origin(origin.as_deref(), text) {
                    PromptOriginClass::Human => talk_count += 1,
                    PromptOriginClass::Peer => fleet_count += 1,
                    PromptOriginClass::TaskNotification | PromptOriginClass::System => {
                        sys_count += 1;
                    }
                }
            }
            FoldEntryKind::AssistantText { .. } => {
                talk_count += 1;
            }
            FoldEntryKind::Notice { subtype, .. } => {
                if is_sys_notice_subtype(subtype.as_deref()) {
                    sys_count += 1;
                } else {
                    talk_count += 1;
                }
            }
            FoldEntryKind::Thinking { .. } => {
                think_count += 1;
            }
            FoldEntryKind::ToolGroup { category, calls } => {
                if calls.is_empty() {
                    cat_counts[ChatFilterSet::tool_index(map_tool_category(*category))] += 1;
                } else {
                    for call in calls {
                        cat_counts[ChatFilterSet::tool_index(map_tool_category(call.category))] +=
                            1;
                    }
                }
            }
        }
    }

    let total_tools: usize = cat_counts.iter().sum();
    let any_present_tool_on = ChatToolCategory::ALL
        .iter()
        .zip(&cat_counts)
        .any(|(&cat, &count)| count > 0 && active.tool_enabled(cat));

    let mut chips = Vec::with_capacity(6 + ChatToolCategory::ALL.len());
    chips.push(ChatFilterChip {
        id: "all".to_owned(),
        label: "All".to_owned(),
        count: entries.len(),
        active: active.is_all_on(),
    });
    chips.push(ChatFilterChip {
        id: "talk".to_owned(),
        label: "Talk".to_owned(),
        count: talk_count,
        active: active.talk,
    });
    if fleet_count > 0 {
        chips.push(ChatFilterChip {
            id: "fleet".to_owned(),
            label: "Fleet".to_owned(),
            count: fleet_count,
            active: active.fleet,
        });
    }
    if sys_count > 0 {
        chips.push(ChatFilterChip {
            id: "sys".to_owned(),
            label: "Sys".to_owned(),
            count: sys_count,
            active: active.sys,
        });
    }
    if think_count > 0 {
        chips.push(ChatFilterChip {
            id: "think".to_owned(),
            label: "Think".to_owned(),
            count: think_count,
            active: active.think,
        });
    }
    if total_tools > 0 {
        chips.push(ChatFilterChip {
            id: "tools".to_owned(),
            label: "Tools".to_owned(),
            count: total_tools,
            active: any_present_tool_on,
        });
    }
    for (cat, &count) in ChatToolCategory::ALL.iter().zip(&cat_counts) {
        if count > 0 {
            chips.push(ChatFilterChip {
                id: ChatFilterAction::category_id(*cat).to_owned(),
                label: cat.label().to_owned(),
                count,
                active: active.tool_enabled(*cat),
            });
        }
    }
    chips
}

fn point_in_rect(x: f32, y: f32, rect: [f32; 4]) -> bool {
    rect[2] > 0.0
        && rect[3] > 0.0
        && x >= rect[0]
        && x <= rect[0] + rect[2]
        && y >= rect[1]
        && y <= rect[1] + rect[3]
}

fn sanitize_single_line_text(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut chars = text.chars().peekable();
    while let Some(ch) = chars.next() {
        match ch {
            '\r' => {
                if chars.peek() == Some(&'\n') {
                    chars.next();
                }
                out.push(' ');
            }
            '\n' | '\t' => out.push(' '),
            c if c.is_control() => {}
            c => out.push(c),
        }
    }
    out
}

fn slice_chars_range(s: &str, start: usize, end: usize) -> &str {
    let mut start_b = s.len();
    let mut end_b = s.len();
    for (i, (b, _)) in s.char_indices().enumerate() {
        if i == start {
            start_b = b;
        }
        if i == end {
            end_b = b;
            break;
        }
    }
    if start >= end || start_b >= s.len() {
        return "";
    }
    let lo = start_b.min(s.len());
    let hi = end_b.clamp(lo, s.len());
    &s[lo..hi]
}

fn char_col_at_x(text: &str, rel_x: f32, char_advance: f32) -> usize {
    if rel_x <= 0.0 || text.is_empty() {
        return 0;
    }
    let adv = char_advance.max(1.0);
    let mut cur_x = 0.0_f32;
    let mut chars_seen = 0usize;
    for ch in text.chars() {
        let mut buf = [0u8; 4];
        let cw = (display_width(ch.encode_utf8(&mut buf)) as f32) * adv;
        if rel_x < cur_x + cw * 0.5 {
            return chars_seen;
        }
        cur_x += cw;
        chars_seen += 1;
    }
    chars_seen
}

fn is_word_char(ch: char) -> bool {
    ch.is_alphanumeric() || ch == '_' || ch == '-' || ch == '/' || ch == '.'
}

fn word_bounds_at(text: &str, col: usize) -> (usize, usize) {
    let chars: Vec<char> = text.chars().collect();
    if chars.is_empty() {
        return (0, 0);
    }
    let idx = col.min(chars.len() - 1);
    let target_word = is_word_char(chars[idx]);
    let target_ws = chars[idx].is_whitespace();
    let matches_class = |c: char| {
        if target_word {
            is_word_char(c)
        } else if target_ws {
            c.is_whitespace()
        } else {
            !is_word_char(c) && !c.is_whitespace()
        }
    };
    let mut lo = idx;
    while lo > 0 && matches_class(chars[lo - 1]) {
        lo -= 1;
    }
    let mut hi = idx + 1;
    while hi < chars.len() && matches_class(chars[hi]) {
        hi += 1;
    }
    (lo, hi)
}

/// Live scrollable Agent Chat surface provider rendering into a native `Arc<UiDrawList>`.
pub struct AgentChatProvider {
    surface_id: SurfaceId,
    binding: AgentChatBinding,
    meta: SurfaceMeta,
    source: FoldSource,
    stream_sock: Option<PathBuf>,
    control_sock: Option<PathBuf>,
    wake: Option<Wake>,
    last_fold_gen: u64,
    last_follow_state: TranscriptFollowState,
    last_loading_older: bool,
    last_first_block_id: Option<u64>,
    last_tail_block_id: Option<u64>,
    last_block_count: usize,
    size: (f32, f32),
    focused: bool,
    visible: bool,
    theme: ThemeTokens,
    font_px: f32,
    font_px_override: Option<f32>,
    scroll: ScrollState,
    filters: ChatFilterSet,
    md_cache: ChatMarkdownCache,
    expanded_blocks: HashSet<u64>,
    expanded_calls: HashSet<(u64, usize)>,
    /// Active reveal animations (`0.0..=1.0`) for blocks currently expanding/collapsing.
    block_reveals: HashMap<u64, f32>,
    /// Active reveal animations (`0.0..=1.0`) for individual tool calls expanding/collapsing.
    call_reveals: HashMap<(u64, usize), f32>,
    /// Anchors `(block_id, viewport_relative_y)` during expand/collapse so headers stay frozen.
    scroll_anchor_pin: Option<(u64, f32)>,
    /// Unread new blocks appended at the live tail while scrolled away from bottom.
    unread_below: usize,
    search_open: bool,
    search_input: TextInputState,
    search_focused: bool,
    composer: MultilineTextInput,
    composer_focused: bool,
    composer_error: Option<String>,
    composer_enter_to_send: bool,
    composer_height_override: Option<f32>,
    composer_resizing: bool,
    composer_resize_start_y: f32,
    composer_resize_start_h: f32,
    composer_dragging_sel: bool,
    /// When `true`, the next rebuild adjusts composer scroll so the caret is visible (set on
    /// edits/caret moves/paste and cleared on manual wheel scrolling inside the composer).
    composer_scroll_to_caret: bool,
    last_composer_geom: ChatComposerGeom,
    timeline_selection: Option<ChatTextSelection>,
    timeline_selecting: bool,
    timeline_select_anchor: Option<ChatTextPos>,
    last_block_tops: Vec<(u64, f32)>,
    last_selectable_lines: Vec<ChatSelectableLine>,
    last_copy_snippets: HashMap<String, String>,
    copied_hit: Option<String>,
    copied_flash_remaining_s: f32,
    copy_on_select: bool,
    animations_enabled: bool,
    last_click_at: Option<Instant>,
    last_click_pos: (f32, f32),
    click_streak: u8,
    hovered_hit: Option<String>,
    scrollbar_dragging: bool,
    last_layout: ChatLayoutGeom,
    cached_draw: Option<Arc<UiDrawList>>,
    dirty: bool,
    status_label: String,
    status_color: [f32; 4],
    waiting: bool,
    harness: String,
    registered_emitted: bool,
    commit_serial: u64,
    content_gen: u64,
    pending_ack: Option<ConfigureSerial>,
    pending_commands: Vec<AgentChatCommand>,
    #[cfg(test)]
    test_min_content_height: f32,
    #[cfg(test)]
    test_hit_boxes: Vec<glyph_ui::UiHitBox>,
}

impl AgentChatProvider {
    /// Start a live Agent Chat provider following `binding` over `stream_sock` (with optional
    /// `control_sock` for backward history paging). When `stream_sock` is `None`, constructs a
    /// safe offline view without spawning background threads.
    pub fn new(
        surface_id: SurfaceId,
        binding: AgentChatBinding,
        stream_sock: Option<PathBuf>,
        control_sock: Option<PathBuf>,
        wake: Wake,
    ) -> Self {
        let source = match stream_sock.clone() {
            Some(stream) => FoldSource::Live(TranscriptFollower::start(
                stream,
                control_sock.clone(),
                binding.transcript_target(),
                Arc::clone(&wake),
            )),
            None => FoldSource::Offline,
        };
        let mut provider = Self::with_source(surface_id, binding, source);
        provider.stream_sock = stream_sock;
        provider.control_sock = control_sock;
        provider.wake = Some(wake);
        provider
    }

    fn with_source(surface_id: SurfaceId, binding: AgentChatBinding, source: FoldSource) -> Self {
        let title = if binding.agent_name.is_empty() {
            "Agent Chat".to_owned()
        } else if let Some(host) = binding.host.as_deref().filter(|h| !h.is_empty()) {
            format!("{}@{}: chat", binding.agent_name, host)
        } else {
            format!("{}: chat", binding.agent_name)
        };
        let meta = SurfaceMeta {
            title,
            app_id: "chat".to_owned(),
            kind: ContentKind::UiTree,
            ..SurfaceMeta::default()
        };
        let theme = ThemeTokens::default();
        let harness = binding.harness.clone();
        Self {
            surface_id,
            binding,
            meta,
            source,
            stream_sock: None,
            control_sock: None,
            wake: None,
            last_fold_gen: 0,
            last_follow_state: TranscriptFollowState::Connecting,
            last_loading_older: false,
            last_first_block_id: None,
            last_tail_block_id: None,
            last_block_count: 0,
            size: DEFAULT_CHAT_SIZE,
            focused: false,
            visible: true,
            font_px: theme.font_px.clamp(CHAT_MIN_FONT_PX, CHAT_MAX_FONT_PX),
            font_px_override: None,
            theme,
            scroll: ScrollState::new_anchored(ScrollAnchor::Bottom),
            filters: ChatFilterSet::all(),
            md_cache: ChatMarkdownCache::new(),
            expanded_blocks: HashSet::new(),
            expanded_calls: HashSet::new(),
            block_reveals: HashMap::new(),
            call_reveals: HashMap::new(),
            scroll_anchor_pin: None,
            unread_below: 0,
            search_open: false,
            search_input: TextInputState::new(),
            search_focused: false,
            composer: MultilineTextInput::new(),
            composer_focused: false,
            composer_error: None,
            composer_enter_to_send: false,
            composer_height_override: None,
            composer_resizing: false,
            composer_resize_start_y: 0.0,
            composer_resize_start_h: 0.0,
            composer_dragging_sel: false,
            composer_scroll_to_caret: false,
            last_composer_geom: ChatComposerGeom::default(),
            timeline_selection: None,
            timeline_selecting: false,
            timeline_select_anchor: None,
            last_block_tops: Vec::new(),
            last_selectable_lines: Vec::new(),
            last_copy_snippets: HashMap::new(),
            copied_hit: None,
            copied_flash_remaining_s: 0.0,
            copy_on_select: !cfg!(target_os = "macos"),
            animations_enabled: true,
            last_click_at: None,
            last_click_pos: (0.0, 0.0),
            click_streak: 0,
            hovered_hit: None,
            scrollbar_dragging: false,
            last_layout: ChatLayoutGeom::default(),
            cached_draw: None,
            dirty: true,
            status_label: String::new(),
            status_color: DEFAULT_STATUS_COLOR,
            waiting: false,
            harness,
            registered_emitted: false,
            commit_serial: 0,
            content_gen: 0,
            pending_ack: None,
            pending_commands: Vec::new(),
            #[cfg(test)]
            test_min_content_height: 0.0,
            #[cfg(test)]
            test_hit_boxes: Vec::new(),
        }
    }

    #[must_use]
    pub fn binding(&self) -> &AgentChatBinding {
        &self.binding
    }

    /// Whether the inline reply composer currently holds text focus.
    #[must_use]
    pub const fn is_composer_focused(&self) -> bool {
        self.composer_focused
    }

    /// Whether the composer has an undoable edit step.
    #[must_use]
    pub fn can_undo(&self) -> bool {
        self.composer.can_undo()
    }

    /// Whether the composer has a redoable edit step.
    #[must_use]
    pub fn can_redo(&self) -> bool {
        self.composer.can_redo()
    }

    /// Synchronize Stage live chat preferences (`fleet.chat_enter_to_send`,
    /// `terminal.copy_on_select`, `anim.enabled`).
    pub fn set_chat_preferences(
        &mut self,
        enter_to_send: bool,
        copy_on_select: bool,
        animations_enabled: bool,
    ) {
        if self.composer_enter_to_send != enter_to_send {
            self.composer_enter_to_send = enter_to_send;
            self.dirty = true;
        }
        self.copy_on_select = copy_on_select;
        if self.animations_enabled != animations_enabled {
            self.animations_enabled = animations_enabled;
            if !animations_enabled {
                let had_anim = !self.block_reveals.is_empty() || !self.call_reveals.is_empty();
                self.block_reveals.clear();
                self.call_reveals.clear();
                if had_anim {
                    self.dirty = true;
                }
            }
        }
    }

    /// Update live agent status/harness badge projected from `FleetBridge`.
    pub fn update_agent_status(
        &mut self,
        status_label: &str,
        status_color: [f32; 4],
        waiting: bool,
        harness: &str,
    ) {
        let mut changed = false;
        if self.status_label != status_label {
            status_label.clone_into(&mut self.status_label);
            changed = true;
        }
        if self.status_color != status_color {
            self.status_color = status_color;
            changed = true;
        }
        if self.waiting != waiting {
            self.waiting = waiting;
            changed = true;
        }
        if !harness.is_empty() && self.harness != harness {
            harness.clone_into(&mut self.harness);
            changed = true;
        }
        if changed {
            self.dirty = true;
        }
    }

    /// Report a send error from `OP_SEND` inline in the composer bar (or `None` on success).
    pub fn set_send_error(&mut self, error: Option<String>) {
        if self.composer_error != error {
            self.composer_error = error;
            self.dirty = true;
        }
    }

    /// Surface a failed `OP_SEND` inline in the composer bar and restore `draft` if the user has
    /// not already started typing a new message, so a failed reply is never silently lost.
    pub fn restore_failed_send(&mut self, error: String, draft: &str) {
        if self.composer.is_empty() && !draft.trim().is_empty() {
            let _ = self.composer.insert_str(draft);
            self.ensure_composer_caret_visible();
        }
        self.composer_error = Some(error);
        self.dirty = true;
    }

    /// Copy whichever text selection is currently active (composer selection, search query, or
    /// chat timeline selection) for Stage's `HostKeyCommand::Copy` shortcut.
    pub fn copy_active_selection(&mut self) -> Option<String> {
        if self.composer_focused {
            if let Some(sel) = self.composer.selected_text() {
                if !sel.is_empty() {
                    return Some(sel.to_owned());
                }
            }
        }
        if self.search_focused && !self.search_input.is_empty() {
            return Some(self.search_input.as_str().to_owned());
        }
        self.extract_timeline_selection()
    }

    /// Determine the desired OS cursor icon at surface-local coordinate `(x, y)`.
    #[must_use]
    pub fn cursor_hint_at(&self, x: f32, y: f32) -> ChatCursorHint {
        if self.composer_resizing {
            return ChatCursorHint::NsResize;
        }
        if self.composer_dragging_sel || self.timeline_selecting {
            return ChatCursorHint::Text;
        }
        let hit_id = self.cached_draw.as_deref().and_then(|dl| dl.hit_test(x, y));
        match hit_id {
            Some(CHAT_COMPOSER_RESIZE_HIT_ID) => ChatCursorHint::NsResize,
            Some(CHAT_COMPOSER_HIT_ID | CHAT_SEARCH_HIT_ID) => ChatCursorHint::Text,
            Some(_) => ChatCursorHint::Pointer,
            None => {
                if point_in_rect(x, y, self.last_layout.list_rect)
                    && self.selectable_line_directly_at(x, y).is_some()
                {
                    ChatCursorHint::Text
                } else {
                    ChatCursorHint::Default
                }
            }
        }
    }

    /// Effective chat content font size in logical pixels (`font_px_override` or theme default).
    #[must_use]
    pub fn effective_font_px(&self) -> f32 {
        self.font_px_override
            .unwrap_or(self.theme.font_px)
            .clamp(CHAT_MIN_FONT_PX, CHAT_MAX_FONT_PX)
    }

    /// Explicit per-pane font size override (`None` when following the theme default).
    #[must_use]
    pub const fn font_px_override(&self) -> Option<f32> {
        self.font_px_override
    }

    /// Apply or clear (`None`) a per-pane font zoom override (`Mod+=`/`-`/`0`).
    pub fn set_font_px_override(&mut self, override_px: Option<f32>) -> bool {
        let next = match override_px {
            Some(px) if px.is_finite() => Some(px.clamp(CHAT_MIN_FONT_PX, CHAT_MAX_FONT_PX)),
            Some(_) => return false,
            None => None,
        };
        let prev_effective = self.font_px;
        let next_effective = next
            .unwrap_or(self.theme.font_px)
            .clamp(CHAT_MIN_FONT_PX, CHAT_MAX_FONT_PX);
        // Zooming into an already-saturated clamp when no change occurs must be a clean no-op
        // instead of silently pinning `font_px_override` to the clamped theme size.
        if next.is_some() && (next_effective - prev_effective).abs() <= 1e-3 {
            return false;
        }
        if self.font_px_override == next {
            return false;
        }
        self.font_px_override = next;
        self.font_px = next_effective;
        if self.composer_focused {
            self.composer_scroll_to_caret = true;
        }
        self.dirty = true;
        true
    }

    fn can_retry_stream(&self) -> bool {
        match &self.source {
            FoldSource::Live(_) => self.stream_sock.is_some() && self.wake.is_some(),
            FoldSource::Offline => false,
            #[cfg(test)]
            FoldSource::Test { .. } => true,
        }
    }

    /// Restart the background [`TranscriptFollower`] after a terminal stream error (`Retry` chip).
    pub fn retry_stream(&mut self) -> bool {
        match &mut self.source {
            FoldSource::Live(_) => {
                let (Some(stream), Some(wake)) = (self.stream_sock.clone(), self.wake.clone())
                else {
                    return false;
                };
                self.source.stop();
                self.source = FoldSource::Live(TranscriptFollower::start(
                    stream,
                    self.control_sock.clone(),
                    self.binding.transcript_target(),
                    wake,
                ));
                self.last_fold_gen = u64::MAX;
                self.last_first_block_id = None;
                self.last_tail_block_id = None;
                self.unread_below = 0;
                self.last_follow_state = TranscriptFollowState::Connecting;
                self.dirty = true;
                true
            }
            FoldSource::Offline => false,
            #[cfg(test)]
            FoldSource::Test {
                state,
                retry_requests,
                ..
            } => {
                *retry_requests += 1;
                *state = TranscriptFollowState::Connecting;
                self.last_fold_gen = u64::MAX;
                self.last_first_block_id = None;
                self.last_tail_block_id = None;
                self.unread_below = 0;
                self.dirty = true;
                true
            }
        }
    }

    /// Sync current Stage [`ThemeTokens`] and rebuild the cached [`UiDrawList`] when dirty.
    pub fn sync_theme(&mut self, theme: &ThemeTokens) {
        if self.theme != *theme {
            self.theme = theme.clone();
            self.font_px = self.effective_font_px();
            self.dirty = true;
        }
        let _ = self.rebuild_if_dirty();
    }

    /// Latest rendered native UI draw list for `WindowContent::Ui`.
    #[must_use]
    pub fn ui_draw_list(&self) -> Option<Arc<UiDrawList>> {
        self.cached_draw.as_ref().map(Arc::clone)
    }

    /// Drain pending host-side actions (`SendMessage`, `JumpToTerminal`, `OpenLink`, `CopyText`,
    /// `CopyPrimary`).
    pub fn take_host_commands(&mut self) -> Vec<AgentChatCommand> {
        std::mem::take(&mut self.pending_commands)
    }

    /// Whether the cached UI draw list has unsynced mutations awaiting a rebuild/redraw.
    #[must_use]
    pub const fn is_dirty(&self) -> bool {
        self.dirty
    }

    /// Whether smooth scrolling, reveal easing, or the `Copied ✓` flash needs another tick.
    #[must_use]
    pub fn is_animating(&self) -> bool {
        self.scroll.is_animating()
            || !self.block_reveals.is_empty()
            || !self.call_reveals.is_empty()
            || self.copied_flash_remaining_s > 0.0
    }

    fn block_reveal_value(&self, block_id: u64, expanded: bool) -> f32 {
        self.block_reveals
            .get(&block_id)
            .copied()
            .unwrap_or(if expanded { 1.0 } else { 0.0 })
    }

    fn call_reveal_value(&self, block_id: u64, idx: usize, expanded: bool) -> f32 {
        self.call_reveals
            .get(&(block_id, idx))
            .copied()
            .unwrap_or(if expanded { 1.0 } else { 0.0 })
    }

    fn seed_reveal(cur: f32, target: f32) -> f32 {
        // Immediate 1/120s opening advance so Frame-1 responds with zero dead-frame lag.
        let alpha = 1.0 - (-EXPAND_EASE_RATE / 120.0).exp();
        (cur + (target - cur) * alpha).clamp(0.0, 1.0)
    }

    fn step_reveal_animations(&mut self, dt_secs: f32) -> bool {
        if !dt_secs.is_finite() || dt_secs <= 0.0 {
            return false;
        }
        if self.block_reveals.is_empty() && self.call_reveals.is_empty() {
            return false;
        }
        let alpha = 1.0 - (-EXPAND_EASE_RATE * dt_secs.min(0.1)).exp();
        let mut moved = false;

        let mut done_blocks = Vec::new();
        for (&bid, cur) in &mut self.block_reveals {
            let target = if self.expanded_blocks.contains(&bid) {
                1.0_f32
            } else {
                0.0_f32
            };
            let next = *cur + (target - *cur) * alpha;
            if (next - target).abs() <= REVEAL_SNAP_EPS {
                done_blocks.push(bid);
            } else {
                *cur = next.clamp(0.0, 1.0);
            }
            moved = true;
        }
        for bid in done_blocks {
            self.block_reveals.remove(&bid);
        }

        let mut done_calls = Vec::new();
        for (&key, cur) in &mut self.call_reveals {
            let target = if self.expanded_calls.contains(&key) {
                1.0_f32
            } else {
                0.0_f32
            };
            let next = *cur + (target - *cur) * alpha;
            if (next - target).abs() <= REVEAL_SNAP_EPS {
                done_calls.push(key);
            } else {
                *cur = next.clamp(0.0, 1.0);
            }
            moved = true;
        }
        for key in done_calls {
            self.call_reveals.remove(&key);
        }

        moved
    }

    fn pin_scroll_anchor_for_block(&mut self, block_id: u64) {
        if let Some(&(_, block_top)) = self.last_block_tops.iter().find(|&&(id, _)| id == block_id)
        {
            let desired_vp_y = block_top - self.scroll.view_top_px();
            self.scroll_anchor_pin = Some((block_id, desired_vp_y));
        }
    }

    fn toggle_block_expand(&mut self, block_id: u64) {
        self.timeline_selection = None;
        self.timeline_selecting = false;
        self.pin_scroll_anchor_for_block(block_id);
        let was_expanded = self.expanded_blocks.contains(&block_id);
        let cur = self.block_reveal_value(block_id, was_expanded);
        let now_expanded = if was_expanded {
            self.expanded_blocks.remove(&block_id);
            false
        } else {
            self.expanded_blocks.insert(block_id);
            true
        };
        if self.animations_enabled {
            let target = if now_expanded { 1.0 } else { 0.0 };
            self.block_reveals
                .insert(block_id, Self::seed_reveal(cur, target));
        } else {
            self.block_reveals.remove(&block_id);
        }
        self.dirty = true;
    }

    fn toggle_call_expand(&mut self, block_id: u64, idx: usize) {
        self.timeline_selection = None;
        self.timeline_selecting = false;
        self.pin_scroll_anchor_for_block(block_id);
        let key = (block_id, idx);
        let was_expanded = self.expanded_calls.contains(&key);
        let cur = self.call_reveal_value(block_id, idx, was_expanded);
        let now_expanded = if was_expanded {
            self.expanded_calls.remove(&key);
            false
        } else {
            self.expanded_calls.insert(key);
            true
        };
        if self.animations_enabled {
            let target = if now_expanded { 1.0 } else { 0.0 };
            self.call_reveals
                .insert(key, Self::seed_reveal(cur, target));
        } else {
            self.call_reveals.remove(&key);
        }
        self.dirty = true;
    }

    fn project_fold(&self) -> ProjectedChat {
        let query_lower = if self.search_open {
            self.search_input.as_str().trim().to_lowercase()
        } else {
            String::new()
        };
        let filtering_search = !query_lower.is_empty();
        let offline = matches!(self.source, FoldSource::Offline);

        self.source.with_fold(|state, loading_older, fold| {
            let filters = build_filter_chips(&fold.entries, self.filters);
            let mut blocks = Vec::with_capacity(fold.entries.len());
            for entry in &fold.entries {
                if !self.filters.matches_entry(entry) {
                    continue;
                }
                let block = self.fold_entry_to_block(entry);
                if filtering_search && !block_matches_search(&block, &query_lower) {
                    continue;
                }
                blocks.push(block);
            }
            let search_matches = if filtering_search { blocks.len() } else { 0 };
            let first_block_id = blocks.first().map(|b| b.id);
            let tail_block_id = blocks.last().map(|b| b.id);
            ProjectedChat {
                blocks,
                filters,
                search_matches,
                has_older_history: fold.has_more_history,
                loading_older,
                connection_label: connection_label_for(state, offline).into_owned(),
                fold_harness: fold.harness.clone(),
                fold_gen: fold.generation,
                follow_state: state.clone(),
                first_block_id,
                tail_block_id,
            }
        })
    }

    fn fold_entry_to_block(&self, entry: &FoldEntry) -> ChatBlock {
        let kind = match &entry.kind {
            FoldEntryKind::UserPrompt { text, origin } => {
                let class = classify_prompt_origin(origin.as_deref(), text);
                match class {
                    PromptOriginClass::Human => {
                        let (extracted_origin, display_body) = extract_human_source_and_body(text);
                        let display_origin = extracted_origin.or_else(|| {
                            origin
                                .as_deref()
                                .map(str::trim)
                                .filter(|o| {
                                    !o.is_empty()
                                        && !o.eq_ignore_ascii_case("human")
                                        && !o.eq_ignore_ascii_case("user")
                                })
                                .map(str::to_owned)
                        });
                        ChatBlockKind::User {
                            text: display_body.to_owned(),
                            origin: display_origin,
                            role: ChatPromptRole::Human,
                            expanded: true,
                            reveal: 1.0,
                        }
                    }
                    PromptOriginClass::Peer => {
                        let sender = parse_peer_sender(text).or_else(|| {
                            origin
                                .as_deref()
                                .is_some_and(|o| o.eq_ignore_ascii_case("peer"))
                                .then(|| "subagent".to_owned())
                        });
                        ChatBlockKind::User {
                            text: text.clone(),
                            origin: origin.clone(),
                            role: ChatPromptRole::Peer { sender },
                            expanded: true,
                            reveal: 1.0,
                        }
                    }
                    PromptOriginClass::TaskNotification => {
                        let exp = self.expanded_blocks.contains(&entry.id);
                        let rev = self.block_reveal_value(entry.id, exp);
                        ChatBlockKind::User {
                            text: text.clone(),
                            origin: origin.clone(),
                            role: ChatPromptRole::TaskNotification {
                                summary: summarize_system_prompt(class, text),
                            },
                            expanded: exp,
                            reveal: rev,
                        }
                    }
                    PromptOriginClass::System => {
                        let exp = self.expanded_blocks.contains(&entry.id);
                        let rev = self.block_reveal_value(entry.id, exp);
                        ChatBlockKind::User {
                            text: text.clone(),
                            origin: origin.clone(),
                            role: ChatPromptRole::System {
                                badge: system_prompt_badge(text).map(str::to_owned),
                                summary: summarize_system_prompt(class, text),
                            },
                            expanded: exp,
                            reveal: rev,
                        }
                    }
                }
            }
            FoldEntryKind::AssistantText { text } => {
                ChatBlockKind::Assistant { text: text.clone() }
            }
            FoldEntryKind::Thinking { text, redacted } => {
                let expanded = !*redacted && self.expanded_blocks.contains(&entry.id);
                let reveal = if *redacted {
                    0.0
                } else {
                    self.block_reveal_value(entry.id, expanded)
                };
                ChatBlockKind::Thinking {
                    text: text.clone(),
                    redacted: *redacted,
                    expanded,
                    reveal,
                }
            }
            FoldEntryKind::ToolGroup { category, calls } => {
                let expanded = self.expanded_blocks.contains(&entry.id);
                let reveal = self.block_reveal_value(entry.id, expanded);
                ChatBlockKind::ToolGroup {
                    category: map_tool_category(*category),
                    expanded,
                    reveal,
                    calls: calls
                        .iter()
                        .enumerate()
                        .map(|(idx, call)| {
                            let call_exp = self.expanded_calls.contains(&(entry.id, idx));
                            let call_rev = self.call_reveal_value(entry.id, idx, call_exp);
                            ChatToolItem {
                                call_id: call.call_id.clone(),
                                name: call.name.clone(),
                                category: map_tool_category(call.category),
                                target: call.target.clone(),
                                detail: call.detail.clone(),
                                status: map_tool_status(call.status),
                                output: call.output.clone(),
                                expanded: call_exp,
                                reveal: call_rev,
                            }
                        })
                        .collect(),
                }
            }
            FoldEntryKind::Notice { text, subtype, .. } => {
                if is_sys_notice_subtype(subtype.as_deref()) {
                    let exp = self.expanded_blocks.contains(&entry.id);
                    let rev = self.block_reveal_value(entry.id, exp);
                    let badge = match subtype.as_deref() {
                        Some("compact_summary") => Some("SYS · compact".to_owned()),
                        Some("local_command") => Some("SYS · cmd".to_owned()),
                        _ => None,
                    };
                    ChatBlockKind::User {
                        text: text.clone(),
                        origin: subtype.clone(),
                        role: ChatPromptRole::System {
                            badge,
                            summary: summarize_notice_subtype(subtype.as_deref(), text),
                        },
                        expanded: exp,
                        reveal: rev,
                    }
                } else {
                    ChatBlockKind::Notice { text: text.clone() }
                }
            }
        };
        ChatBlock {
            id: entry.id,
            timestamp: entry.timestamp.clone(),
            abandoned: entry.abandoned,
            kind,
        }
    }

    fn ensure_composer_caret_visible(&mut self) {
        self.composer_scroll_to_caret = true;
        let max_cols = self.last_composer_geom.max_cols.max(1);
        let line_h = if self.last_composer_geom.line_h > 0.0 {
            self.last_composer_geom.line_h
        } else {
            (self.font_px * 1.42).round().max(14.0)
        };
        let vp_h = if self.last_composer_geom.viewport_height > 0.0 {
            self.last_composer_geom.viewport_height
        } else {
            line_h
        };
        let _ = self.composer.ensure_caret_visible(max_cols, line_h, vp_h);
    }

    #[expect(
        clippy::too_many_arguments,
        reason = "renders borrowed AgentChatModel with md_cache across initial and scroll-adjusted passes"
    )]
    fn render_chat_view(
        &mut self,
        projected: &ProjectedChat,
        w: f32,
        h: f32,
        host: &str,
        harness: &str,
        placeholder: &str,
        waiting_hint: Option<&str>,
        retry_available: bool,
        scroll_offset_px: f32,
        composer_scroll_px: f32,
        unread_below: usize,
        show_jump_latest: bool,
    ) -> glyph_ui::AgentChatOutput {
        let model = AgentChatModel {
            agent_name: &self.binding.agent_name,
            host,
            harness,
            status_label: &self.status_label,
            status_color: self.status_color,
            waiting_hint,
            connection_label: &projected.connection_label,
            blocks: &projected.blocks,
            filters: &projected.filters,
            search_open: self.search_open,
            search_query: self.search_input.as_str(),
            search_cursor: self.search_input.cursor_chars(),
            search_matches: projected.search_matches,
            composer_text: self.composer.as_str(),
            composer_cursor: self.composer.cursor_chars(),
            composer_wrap_end_affinity: self.composer.wrap_end_affinity(),
            composer_focused: self.composer_focused,
            composer_placeholder: placeholder,
            composer_error: self.composer_error.as_deref(),
            composer_selection: self.composer.selection_range(),
            composer_scroll_px,
            composer_height_override: self.composer_height_override,
            composer_enter_to_send: self.composer_enter_to_send,
            selection: self.timeline_selection,
            copied_hit: self.copied_hit.as_deref(),
            unread_below,
            show_jump_latest,
            retry_available,
            has_older_history: projected.has_older_history,
            loading_older: projected.loading_older,
            scroll_offset_px,
            hovered_hit: self.hovered_hit.as_deref(),
            font_px: self.font_px,
        };
        build_agent_chat_view_cached(&model, w, h, &self.theme, &mut self.md_cache)
    }

    fn rebuild_if_dirty(&mut self) -> bool {
        let (cur_gen, cur_state, cur_loading) = self.source.meta_snapshot();
        if cur_gen != self.last_fold_gen
            || cur_state != self.last_follow_state
            || cur_loading != self.last_loading_older
        {
            self.dirty = true;
        }
        if !self.dirty && self.cached_draw.is_some() {
            return false;
        }

        let prev_fold_gen = self.last_fold_gen;
        let prev_tail_block_id = self.last_tail_block_id;
        let prev_block_count = self.last_block_count;
        let projected = self.project_fold();
        self.last_fold_gen = projected.fold_gen;
        self.last_follow_state = projected.follow_state.clone();
        self.last_loading_older = projected.loading_older;

        let w = self.size.0.max(1.0);
        let h = self.size.1.max(1.0);
        let prev_content_h = self.scroll.content_height();
        let painted_view_top = self.scroll.view_top_px();
        let waiting_hint = self.waiting.then_some(WAITING_PROMPT_HINT);
        let host = self.binding.host.clone().unwrap_or_default();
        let harness = if !self.harness.is_empty() {
            self.harness.clone()
        } else if !projected.fold_harness.is_empty() {
            projected.fold_harness.clone()
        } else {
            self.binding.harness.clone()
        };
        let placeholder = if self.binding.agent_name.is_empty() {
            Cow::Borrowed("Send a message…")
        } else {
            Cow::Owned(format!("Message {}…", self.binding.agent_name))
        };

        // Update unread count before building view when live tail grew while scrolled up.
        let fold_gen_changed = projected.fold_gen != prev_fold_gen;
        if fold_gen_changed
            && self.scroll.offset_px() > LIVE_BOTTOM_EPS_PX
            && prev_tail_block_id.is_some()
            && projected.tail_block_id != prev_tail_block_id
            && projected.first_block_id == self.last_first_block_id
        {
            let added = prev_tail_block_id
                .and_then(|old_tail| {
                    projected
                        .blocks
                        .iter()
                        .rposition(|b| b.id == old_tail)
                        .map(|idx| projected.blocks.len().saturating_sub(idx + 1))
                })
                .unwrap_or_else(|| projected.blocks.len().saturating_sub(prev_block_count));
            self.unread_below = self.unread_below.saturating_add(added);
        }
        if self.scroll.offset_px() <= LIVE_BOTTOM_EPS_PX {
            self.unread_below = 0;
        }

        let initial_show_jump = self.scroll.max_scroll_px() > LIVE_BOTTOM_EPS_PX
            && (self.scroll.offset_px() > JUMP_LATEST_THRESHOLD_PX || self.unread_below > 0);
        let initial_unread = self.unread_below;
        let retry_available = matches!(self.last_follow_state, TranscriptFollowState::Error(_))
            && self.can_retry_stream();

        let init_comp_scroll = self.composer.scroll_px();
        let mut out = self.render_chat_view(
            &projected,
            w,
            h,
            &host,
            &harness,
            placeholder.as_ref(),
            waiting_hint,
            retry_available,
            painted_view_top,
            init_comp_scroll,
            initial_unread,
            initial_show_jump,
        );
        #[cfg(test)]
        let effective_content_h = out.content_height.max(self.test_min_content_height);
        #[cfg(not(test))]
        let effective_content_h = out.content_height;

        self.scroll
            .set_bounds(effective_content_h, out.viewport_height);

        let is_revealing = !self.block_reveals.is_empty() || !self.call_reveals.is_empty();
        if let Some((pin_bid, desired_vp_y)) = self.scroll_anchor_pin {
            if let Some(&(_, new_top)) = out.block_tops.iter().find(|&&(id, _)| id == pin_bid) {
                let max_s = self.scroll.max_scroll_px();
                let want_view_top = (new_top - desired_vp_y).clamp(0.0, max_s);
                let want_offset = (max_s - want_view_top).clamp(0.0, max_s);
                let _ = self.scroll.set_offset_px(want_offset);
            }
            if !is_revealing {
                self.scroll_anchor_pin = None;
            }
        } else if prev_content_h > 0.0
            && effective_content_h > prev_content_h
            && fold_gen_changed
            && !self.composer_resizing
            && projected.first_block_id.is_some()
            && projected.first_block_id == self.last_first_block_id
        {
            self.scroll
                .adjust_on_content_append(effective_content_h - prev_content_h);
        }

        self.last_first_block_id = projected.first_block_id;
        self.last_tail_block_id = projected.tail_block_id;
        self.last_block_count = projected.blocks.len();

        if self.scroll.offset_px() <= LIVE_BOTTOM_EPS_PX {
            self.unread_below = 0;
        }

        // Clamp composer internal scroll to its freshly measured viewport & content bounds;
        // only auto-scroll back to the caret when an edit/caret move requested it so manual
        // wheel scrolling inside a focused overflowing composer sticks cleanly.
        let prev_comp_scroll = self.composer.scroll_px();
        let _ = self.composer.set_scroll_px(
            prev_comp_scroll,
            out.composer_geom.content_height,
            out.composer_geom.viewport_height,
        );
        if self.composer_focused && self.composer_scroll_to_caret {
            let _ = self.composer.ensure_caret_visible(
                out.composer_geom.max_cols.max(1),
                out.composer_geom.line_h.max(1.0),
                out.composer_geom.viewport_height.max(1.0),
            );
        }
        self.composer_scroll_to_caret = false;
        let next_comp_scroll = self.composer.scroll_px();

        let adjusted_view_top = self.scroll.view_top_px();
        let next_show_jump = self.scroll.max_scroll_px() > LIVE_BOTTOM_EPS_PX
            && (self.scroll.offset_px() > JUMP_LATEST_THRESHOLD_PX || self.unread_below > 0);
        if (adjusted_view_top - painted_view_top).abs() > 0.5
            || (next_comp_scroll - prev_comp_scroll).abs() > 0.5
            || next_show_jump != initial_show_jump
            || self.unread_below != initial_unread
        {
            out = self.render_chat_view(
                &projected,
                w,
                h,
                &host,
                &harness,
                placeholder.as_ref(),
                waiting_hint,
                retry_available,
                adjusted_view_top,
                next_comp_scroll,
                self.unread_below,
                next_show_jump,
            );
        }

        #[cfg(test)]
        if !self.test_hit_boxes.is_empty() {
            out.draw_list
                .hit_boxes
                .extend(self.test_hit_boxes.iter().cloned());
        }

        self.last_layout = ChatLayoutGeom {
            content_height: effective_content_h,
            viewport_height: out.viewport_height,
            list_rect: out.list_rect,
            composer_rect: out.composer_rect,
        };
        self.last_composer_geom = out.composer_geom;
        self.last_block_tops = out.block_tops;
        self.last_selectable_lines = out.selectable_lines;
        self.last_copy_snippets = out
            .copy_snippets
            .into_iter()
            .map(|s| (s.hit_id, s.text))
            .collect();
        self.cached_draw = Some(Arc::new(out.draw_list));
        self.dirty = false;
        self.content_gen = self.content_gen.wrapping_add(1);
        true
    }

    fn scrub_scrollbar(&mut self, y: f32) {
        self.scroll_anchor_pin = None;
        let vp_y = self.last_layout.list_rect[1];
        let vp_h = self.last_layout.list_rect[3].max(self.last_layout.viewport_height);
        let content_h = self
            .last_layout
            .content_height
            .max(self.scroll.content_height());
        if let Some(frac) =
            ScrollbarGeom::y_to_thumb_fraction(y, vp_y, vp_h, content_h, ScrollbarMetrics::STAGE)
        {
            if self.scroll.set_thumb_fraction(frac) {
                if self.scroll.offset_px() <= LIVE_BOTTOM_EPS_PX {
                    self.unread_below = 0;
                }
                self.dirty = true;
            }
        }
    }

    fn submit_composer(&mut self) {
        let trimmed = self.composer.as_str().trim();
        if trimmed.is_empty() {
            return;
        }
        self.pending_commands.push(AgentChatCommand::SendMessage {
            agent: self.binding.agent_name.clone(),
            host: self.binding.host.clone(),
            text: trimmed.to_owned(),
        });
        self.composer.clear();
        self.composer_error = None;
        self.dirty = true;
    }

    fn advance_click_streak(&mut self, x: f32, y: f32) -> u8 {
        let now = Instant::now();
        let is_chain = self.last_click_at.is_some_and(|prev| {
            now.duration_since(prev).as_millis() <= MULTI_CLICK_WINDOW_MS
                && (x - self.last_click_pos.0).hypot(y - self.last_click_pos.1)
                    <= MULTI_CLICK_RADIUS_PX
        });
        self.click_streak = if is_chain {
            (self.click_streak % 3) + 1
        } else {
            1
        };
        self.last_click_at = Some(now);
        self.last_click_pos = (x, y);
        self.click_streak
    }

    fn composer_visual_coords(&self, x: f32, y: f32) -> (usize, usize, f32) {
        let g = self.last_composer_geom;
        let max_cols = g.max_cols.max(1);
        let line_h = if g.line_h > 0.0 {
            g.line_h
        } else {
            (self.font_px * 1.42).round().max(14.0)
        };
        let adv = if g.char_advance > 0.0 {
            g.char_advance
        } else {
            (self.font_px * self.theme.effective_char_aspect()).max(1.0)
        };
        let rel_x = (x - g.text_rect[0]).max(0.0);
        let rel_y = (y - g.text_rect[1] + self.composer.scroll_px()).max(0.0);
        let visual_line = (rel_y / line_h).floor() as usize;
        let visual_col = rel_x / adv;
        (max_cols, visual_line, visual_col)
    }

    fn selectable_line_directly_at(&self, x: f32, y: f32) -> Option<usize> {
        let content_y = y - self.last_layout.list_rect[1] + self.scroll.view_top_px();
        self.last_selectable_lines.iter().position(|line| {
            content_y >= line.content_y - 2.0
                && content_y <= line.content_y + line.height + 2.0
                && x >= line.x - 4.0
                && x <= line.x + line.width + 6.0
        })
    }

    fn text_pos_at_timeline(&self, x: f32, y: f32, allow_nearest: bool) -> Option<ChatTextPos> {
        if self.last_selectable_lines.is_empty() {
            return None;
        }
        let content_y = y - self.last_layout.list_rect[1] + self.scroll.view_top_px();
        let horiz_dist = |line: &ChatSelectableLine| -> f32 {
            if x < line.x {
                line.x - x
            } else if x > line.x + line.width {
                x - (line.x + line.width)
            } else {
                0.0
            }
        };
        let vert_dist = |line: &ChatSelectableLine| -> f32 {
            if content_y < line.content_y {
                line.content_y - content_y
            } else if content_y > line.content_y + line.height {
                content_y - (line.content_y + line.height)
            } else {
                0.0
            }
        };

        // Pick the line covering `content_y` with smallest horizontal distance to `x` so multi-
        // column GFM table rows resolve clicks to the exact column cell under the pointer.
        let line_idx = if let Some((exact, _)) = self
            .last_selectable_lines
            .iter()
            .enumerate()
            .filter(|(_, line)| {
                content_y >= line.content_y && content_y <= line.content_y + line.height
            })
            .min_by(|(_, a), (_, b)| horiz_dist(a).total_cmp(&horiz_dist(b)))
        {
            exact
        } else if allow_nearest {
            self.last_selectable_lines
                .iter()
                .enumerate()
                .min_by(|(_, a), (_, b)| {
                    vert_dist(a)
                        .total_cmp(&vert_dist(b))
                        .then_with(|| horiz_dist(a).total_cmp(&horiz_dist(b)))
                })
                .map(|(i, _)| i)?
        } else {
            return None;
        };

        let line = &self.last_selectable_lines[line_idx];
        let char_col = char_col_at_x(&line.text, x - line.x, line.char_advance);
        Some(ChatTextPos {
            block_id: line.block_id,
            line_idx: line.line_idx,
            char_col,
        })
    }

    fn extract_timeline_selection(&self) -> Option<String> {
        let sel = self.timeline_selection?;
        if self.last_selectable_lines.is_empty() {
            return None;
        }
        let find_idx = |pos: ChatTextPos| {
            self.last_selectable_lines
                .iter()
                .position(|l| l.block_id == pos.block_id && l.line_idx == pos.line_idx)
        };
        let i0 = find_idx(sel.start)?;
        let i1 = find_idx(sel.end)?;
        let ((lo_i, lo_c), (hi_i, hi_c)) = if (i0, sel.start.char_col) <= (i1, sel.end.char_col) {
            ((i0, sel.start.char_col), (i1, sel.end.char_col))
        } else {
            ((i1, sel.end.char_col), (i0, sel.start.char_col))
        };
        if lo_i == hi_i && lo_c == hi_c {
            return None;
        }
        let mut out = String::new();
        let mut prev_block = None;
        for (idx, line) in self
            .last_selectable_lines
            .iter()
            .enumerate()
            .take(hi_i + 1)
            .skip(lo_i)
        {
            if let Some(prev) = prev_block {
                if prev != line.block_id {
                    out.push_str("\n\n");
                } else {
                    match line.join_prev {
                        ChatLineJoin::Newline => out.push('\n'),
                        ChatLineJoin::Space => out.push(' '),
                        ChatLineJoin::None => {}
                    }
                }
            }
            let len = line.text.chars().count();
            let c0 = if idx == lo_i { lo_c.min(len) } else { 0 };
            let c1 = if idx == hi_i { hi_c.min(len) } else { len };
            out.push_str(slice_chars_range(&line.text, c0, c1));
            prev_block = Some(line.block_id);
        }
        (!out.is_empty()).then_some(out)
    }

    fn handle_left_click(&mut self, x: f32, y: f32, mods: Modifiers) {
        let streak = self.advance_click_streak(x, y);
        let hit = self
            .cached_draw
            .as_deref()
            .and_then(|dl| dl.hit_test(x, y))
            .map(str::to_owned);
        match hit.as_deref() {
            Some(id) if id.starts_with(CHAT_FILTER_HIT_PREFIX) => {
                let suffix = &id[CHAT_FILTER_HIT_PREFIX.len()..];
                if let Some(action) = ChatFilterAction::parse(suffix) {
                    let present_tools = self
                        .source
                        .with_fold(|_, _, fold| present_tool_mask(&fold.entries));
                    if self.filters.apply_click(action, mods.shift, present_tools) {
                        self.scroll_anchor_pin = None;
                        self.timeline_selection = None;
                        self.unread_below = 0;
                        self.scroll.scroll_to_bottom();
                        self.dirty = true;
                    }
                }
            }
            Some(CHAT_RETRY_HIT_ID) => {
                let _ = self.retry_stream();
            }
            Some(id)
                if id.starts_with(CHAT_COPY_BLOCK_HIT_PREFIX)
                    || id.starts_with(CHAT_COPY_CODE_HIT_PREFIX)
                    || id.starts_with(CHAT_COPY_CALL_HIT_PREFIX) =>
            {
                if let Some(text) = self.last_copy_snippets.get(id).cloned() {
                    self.pending_commands.push(AgentChatCommand::CopyText(text));
                    self.copied_hit = Some(id.to_owned());
                    self.copied_flash_remaining_s = COPIED_FLASH_SECS;
                    self.dirty = true;
                }
            }
            Some(id) if id.starts_with(CHAT_TOGGLE_BLOCK_HIT_PREFIX) => {
                if let Ok(bid) = id[CHAT_TOGGLE_BLOCK_HIT_PREFIX.len()..].parse::<u64>() {
                    self.toggle_block_expand(bid);
                }
            }
            Some(id) if id.starts_with(CHAT_TOGGLE_CALL_HIT_PREFIX) => {
                let rest = &id[CHAT_TOGGLE_CALL_HIT_PREFIX.len()..];
                if let Some((bid_s, idx_s)) = rest.split_once(':') {
                    if let (Ok(bid), Ok(idx)) = (bid_s.parse::<u64>(), idx_s.parse::<usize>()) {
                        self.toggle_call_expand(bid, idx);
                    }
                }
            }
            Some(CHAT_LOAD_OLDER_HIT_ID) => {
                self.scroll_anchor_pin = None;
                self.source.request_older_page();
                self.dirty = true;
            }
            Some(CHAT_JUMP_LATEST_HIT_ID) => {
                self.scroll_anchor_pin = None;
                self.unread_below = 0;
                self.scroll.scroll_to_bottom();
                self.dirty = true;
            }
            Some(CHAT_SEARCH_HIT_ID) => {
                self.search_open = true;
                self.search_focused = true;
                self.composer_focused = false;
                self.dirty = true;
            }
            Some(CHAT_SEARCH_CLEAR_HIT_ID) => {
                self.search_open = false;
                self.search_input.clear();
                self.search_focused = false;
                self.scroll_anchor_pin = None;
                self.timeline_selection = None;
                self.unread_below = 0;
                self.dirty = true;
            }
            Some(CHAT_COMPOSER_RESIZE_HIT_ID) => {
                if streak >= 2 {
                    if self.composer_height_override.take().is_some() {
                        if self.composer_focused {
                            self.composer_scroll_to_caret = true;
                        }
                        self.dirty = true;
                    }
                    self.composer_resizing = false;
                } else {
                    self.composer_resizing = true;
                    self.composer_resize_start_y = y;
                    self.composer_resize_start_h =
                        self.last_layout.composer_rect[3].max(COMPOSER_MIN_OVERRIDE_H);
                }
            }
            Some(CHAT_COMPOSER_HIT_ID) => {
                self.composer_focused = true;
                self.search_focused = false;
                self.timeline_selection = None;
                self.timeline_selecting = false;
                let (max_cols, vline, vcol) = self.composer_visual_coords(x, y);
                if self.last_composer_geom.text_rect[2] > 0.0 {
                    match streak {
                        2 => {
                            let idx = self.composer.char_idx_at_visual(max_cols, vline, vcol);
                            let _ = self.composer.select_word_at(idx);
                            self.composer_dragging_sel = false;
                        }
                        3 => {
                            let idx = self.composer.char_idx_at_visual(max_cols, vline, vcol);
                            let _ = self.composer.select_line_at(idx);
                            self.composer_dragging_sel = false;
                        }
                        _ => {
                            let _ = self
                                .composer
                                .set_cursor_from_click(max_cols, vline, vcol, mods.shift);
                            self.composer_dragging_sel = true;
                        }
                    }
                    self.ensure_composer_caret_visible();
                }
                self.dirty = true;
            }
            Some(CHAT_SEND_HIT_ID) => {
                self.submit_composer();
            }
            Some(CHAT_JUMP_TERMINAL_HIT_ID) => {
                self.pending_commands.push(AgentChatCommand::JumpToTerminal);
            }
            Some(id) if id.starts_with(CHAT_LINK_HIT_PREFIX) => {
                if let Some(url) = parse_chat_link_hit(id) {
                    self.pending_commands
                        .push(AgentChatCommand::OpenLink(url.to_owned()));
                }
            }
            Some(CHAT_SCROLLBAR_HIT_ID) => {
                self.scrollbar_dragging = true;
                self.scrub_scrollbar(y);
            }
            _ => {
                let mut changed = false;
                if self.composer_focused || self.search_focused {
                    self.composer_focused = false;
                    self.search_focused = false;
                    changed = true;
                }
                if point_in_rect(x, y, self.last_layout.list_rect) {
                    if let Some(pos) = self.text_pos_at_timeline(x, y, true) {
                        match streak {
                            2 => {
                                if let Some(line) = self.last_selectable_lines.iter().find(|l| {
                                    l.block_id == pos.block_id && l.line_idx == pos.line_idx
                                }) {
                                    let (lo, hi) = word_bounds_at(&line.text, pos.char_col);
                                    if lo < hi {
                                        self.timeline_selection = Some(ChatTextSelection {
                                            start: ChatTextPos {
                                                char_col: lo,
                                                ..pos
                                            },
                                            end: ChatTextPos {
                                                char_col: hi,
                                                ..pos
                                            },
                                        });
                                        if self.copy_on_select {
                                            if let Some(text) = self.extract_timeline_selection() {
                                                self.pending_commands
                                                    .push(AgentChatCommand::CopyPrimary(text));
                                            }
                                        }
                                        changed = true;
                                    }
                                }
                                self.timeline_selecting = false;
                            }
                            3 => {
                                if let Some(line) = self.last_selectable_lines.iter().find(|l| {
                                    l.block_id == pos.block_id && l.line_idx == pos.line_idx
                                }) {
                                    let len = line.text.chars().count();
                                    if len > 0 {
                                        self.timeline_selection = Some(ChatTextSelection {
                                            start: ChatTextPos { char_col: 0, ..pos },
                                            end: ChatTextPos {
                                                char_col: len,
                                                ..pos
                                            },
                                        });
                                        if self.copy_on_select {
                                            if let Some(text) = self.extract_timeline_selection() {
                                                self.pending_commands
                                                    .push(AgentChatCommand::CopyPrimary(text));
                                            }
                                        }
                                        changed = true;
                                    }
                                }
                                self.timeline_selecting = false;
                            }
                            _ => {
                                if mods.shift {
                                    if let Some(anchor) = self.timeline_select_anchor {
                                        self.timeline_selection = Some(ChatTextSelection {
                                            start: anchor,
                                            end: pos,
                                        });
                                        self.timeline_selecting = true;
                                        changed = true;
                                    } else {
                                        self.timeline_select_anchor = Some(pos);
                                        self.timeline_selecting = true;
                                    }
                                } else {
                                    if self.timeline_selection.take().is_some() {
                                        changed = true;
                                    }
                                    self.timeline_select_anchor = Some(pos);
                                    self.timeline_selecting = true;
                                }
                            }
                        }
                    } else if self.timeline_selection.take().is_some() {
                        changed = true;
                    }
                } else if self.timeline_selection.take().is_some() {
                    changed = true;
                }
                if changed {
                    self.dirty = true;
                }
            }
        }
    }

    fn edit_text_input(
        input: &mut TextInputState,
        key: &str,
        text: Option<&str>,
        mods: Modifiers,
    ) -> bool {
        if mods.super_key {
            return false;
        }
        if mods.alt && !mods.ctrl {
            // On macOS, Option+key produces composed printable characters (accented letters,
            // symbols) that should land in text inputs; on Linux/other platforms, Alt+key is a
            // shortcut chord and must not insert stray letters.
            if !cfg!(target_os = "macos") {
                return false;
            }
            let Some(composed) = text.filter(|s| !s.is_empty() && !s.chars().any(char::is_control))
            else {
                return false;
            };
            return input.insert_str(composed);
        }
        if mods.ctrl {
            if mods.alt {
                return false;
            }
            return match key.to_ascii_lowercase().as_str() {
                "w" => input.delete_prev_word(),
                "u" => input.clear(),
                "a" => input.move_home(),
                "e" => input.move_end(),
                _ => false,
            };
        }
        match key {
            "Backspace" => input.backspace(),
            "Delete" => input.delete_forward(),
            "ArrowLeft" | "Left" => input.move_left(),
            "ArrowRight" | "Right" => input.move_right(),
            "Home" => input.move_home(),
            "End" => input.move_end(),
            _ => {
                let insert = text.or_else(|| {
                    (key.chars().count() == 1 && !key.chars().any(char::is_control)).then_some(key)
                });
                insert.is_some_and(|s| input.insert_str(s))
            }
        }
    }

    fn edit_composer_key(&mut self, key: &str, text: Option<&str>, mods: Modifiers) -> bool {
        let max_cols = self.last_composer_geom.max_cols.max(1);
        let is_macos = cfg!(target_os = "macos");
        let primary = if is_macos {
            mods.super_key && !mods.ctrl && !mods.alt
        } else {
            mods.ctrl && !mods.super_key && !mods.alt
        };
        let word_mod = if is_macos {
            mods.alt && !mods.ctrl && !mods.super_key
        } else {
            mods.ctrl && !mods.alt && !mods.super_key
        };

        // Explicit send chord: Cmd+Enter (macOS) or Ctrl+Enter (all platforms).
        if matches!(key, "Enter" | "Return")
            && ((is_macos && mods.super_key && !mods.alt && !mods.ctrl)
                || (mods.ctrl && !mods.alt && !mods.super_key))
        {
            self.submit_composer();
            return true;
        }

        // Plain / Shift / Alt Enter: toggleable via `fleet.chat_enter_to_send`.
        if matches!(key, "Enter" | "Return") && !mods.ctrl && !mods.super_key {
            if self.composer_enter_to_send && !mods.shift && !mods.alt {
                self.submit_composer();
                return true;
            }
            let changed = self.composer.insert_newline();
            if changed {
                self.composer_error = None;
                self.ensure_composer_caret_visible();
            }
            return changed;
        }

        let key_lower = key.to_ascii_lowercase();

        // Undo / Redo: Cmd+Z / Cmd+Shift+Z on macOS, Ctrl+Z / Ctrl+Shift+Z / Ctrl+Y everywhere.
        if (primary || (mods.ctrl && !mods.alt && !mods.super_key)) && key_lower == "z" {
            let changed = if mods.shift {
                self.composer.redo()
            } else {
                self.composer.undo()
            };
            if changed {
                self.composer_error = None;
                self.ensure_composer_caret_visible();
            }
            return changed;
        }
        if (primary || (mods.ctrl && !mods.alt && !mods.super_key))
            && key_lower == "y"
            && !mods.shift
        {
            let changed = self.composer.redo();
            if changed {
                self.composer_error = None;
                self.ensure_composer_caret_visible();
            }
            return changed;
        }

        // Select All / Copy / Cut via primary modifier.
        if primary && !mods.shift {
            match key_lower.as_str() {
                "a" => {
                    return self.composer.select_all();
                }
                "c" => {
                    if let Some(sel) = self.composer.selected_text() {
                        if !sel.is_empty() {
                            self.pending_commands
                                .push(AgentChatCommand::CopyText(sel.to_owned()));
                        }
                    }
                    return false;
                }
                "x" => {
                    if let Some(cut) = self.composer.cut_selection() {
                        self.pending_commands.push(AgentChatCommand::CopyText(cut));
                        self.composer_error = None;
                        self.ensure_composer_caret_visible();
                        return true;
                    }
                    return false;
                }
                "v" => {
                    self.pending_commands.push(AgentChatCommand::RequestPaste);
                    return false;
                }
                _ => {}
            }
        }

        // macOS Cmd+Arrow / Cmd+Backspace line & doc navigation.
        if is_macos && mods.super_key && !mods.ctrl && !mods.alt {
            let changed = match key {
                "ArrowLeft" | "Left" => self.composer.move_line_start(max_cols, mods.shift),
                "ArrowRight" | "Right" => self.composer.move_line_end(max_cols, mods.shift),
                "ArrowUp" | "Up" => self.composer.move_doc_start(mods.shift),
                "ArrowDown" | "Down" => self.composer.move_doc_end(mods.shift),
                "Backspace" => self.composer.delete_to_line_start(max_cols),
                _ => false,
            };
            if changed {
                self.ensure_composer_caret_visible();
            }
            return changed;
        }
        if mods.super_key {
            return false;
        }

        // Word-level navigation and deletion (`Alt` on macOS, `Ctrl` on Linux).
        if word_mod {
            let handled = match key {
                "ArrowLeft" | "Left" => Some(self.composer.move_word_left(mods.shift)),
                "ArrowRight" | "Right" => Some(self.composer.move_word_right(mods.shift)),
                "Backspace" => Some(self.composer.delete_word_backward()),
                "Delete" => Some(self.composer.delete_word_forward()),
                "Home" if mods.ctrl => Some(self.composer.move_doc_start(mods.shift)),
                "End" if mods.ctrl => Some(self.composer.move_doc_end(mods.shift)),
                _ => None,
            };
            if let Some(changed) = handled {
                if changed {
                    self.composer_error = None;
                    self.ensure_composer_caret_visible();
                }
                return changed;
            }
        }

        // Emacs/Unix Ctrl line-editing chords (`Ctrl+W/U/K/E`, and `Ctrl+A` on macOS).
        if mods.ctrl {
            if mods.alt {
                return false;
            }
            let changed = match key_lower.as_str() {
                "w" => self.composer.delete_word_backward(),
                "u" => self.composer.delete_to_line_start(max_cols),
                "k" => self.composer.delete_to_line_end(max_cols),
                "e" => self.composer.move_line_end(max_cols, mods.shift),
                "a" if is_macos => self.composer.move_line_start(max_cols, mods.shift),
                "home" => self.composer.move_doc_start(mods.shift),
                "end" => self.composer.move_doc_end(mods.shift),
                _ => false,
            };
            if changed {
                self.composer_error = None;
                self.ensure_composer_caret_visible();
            }
            return changed;
        }

        // Alt+key: on macOS allow Option-composed printable chars; ignore non-macOS Alt chords.
        if mods.alt {
            if !is_macos {
                return false;
            }
            let Some(composed) = text.filter(|s| !s.is_empty() && !s.chars().any(char::is_control))
            else {
                return false;
            };
            let changed = self.composer.insert_str(composed);
            if changed {
                self.composer_error = None;
                self.ensure_composer_caret_visible();
            }
            return changed;
        }

        let changed = match key {
            "Backspace" => self.composer.backspace(),
            "Delete" => self.composer.delete_forward(),
            "ArrowLeft" | "Left" => self.composer.move_left(mods.shift),
            "ArrowRight" | "Right" => self.composer.move_right(mods.shift),
            "ArrowUp" | "Up" => self.composer.move_up(max_cols, mods.shift),
            "ArrowDown" | "Down" => self.composer.move_down(max_cols, mods.shift),
            "Home" => self.composer.move_line_start(max_cols, mods.shift),
            "End" => self.composer.move_line_end(max_cols, mods.shift),
            "Tab" => false,
            _ => {
                let insert = text.or_else(|| {
                    (key.chars().count() == 1 && !key.chars().any(char::is_control)).then_some(key)
                });
                insert.is_some_and(|s| self.composer.insert_str(s))
            }
        };
        if changed {
            self.composer_error = None;
            self.ensure_composer_caret_visible();
        }
        changed
    }

    fn scroll_to_edge(&mut self, top: bool) -> bool {
        self.scroll_anchor_pin = None;
        let before = self.scroll.offset_px();
        if top {
            self.scroll.scroll_to_top();
        } else {
            self.unread_below = 0;
            self.scroll.scroll_to_bottom();
        }
        (self.scroll.offset_px() - before).abs() > 1e-4
    }

    fn handle_key(&mut self, key: &str, text: Option<&str>, mods: Modifiers) {
        if self.search_focused {
            let primary = if cfg!(target_os = "macos") {
                mods.super_key && !mods.ctrl && !mods.alt
            } else {
                mods.ctrl && !mods.super_key && !mods.alt
            };
            if primary && !mods.shift && key.eq_ignore_ascii_case("v") {
                self.pending_commands.push(AgentChatCommand::RequestPaste);
                return;
            }
            match key {
                "Escape" => {
                    self.search_open = false;
                    self.search_input.clear();
                    self.search_focused = false;
                    self.scroll_anchor_pin = None;
                    self.timeline_selection = None;
                    self.unread_below = 0;
                    self.dirty = true;
                }
                "Enter" | "Return" => {
                    self.search_focused = false;
                    self.dirty = true;
                }
                _ => {
                    if Self::edit_text_input(&mut self.search_input, key, text, mods) {
                        self.scroll_anchor_pin = None;
                        self.timeline_selection = None;
                        self.unread_below = 0;
                        self.dirty = true;
                    }
                }
            }
            return;
        }

        if self.composer_focused {
            if key == "Escape" {
                self.composer_focused = false;
                self.dirty = true;
                return;
            }
            if self.edit_composer_key(key, text, mods) {
                self.dirty = true;
            }
            return;
        }

        // Unfocused shortcuts: allow Ctrl/Cmd+C to copy timeline selection cleanly.
        let primary = if cfg!(target_os = "macos") {
            mods.super_key && !mods.ctrl && !mods.alt
        } else {
            mods.ctrl && !mods.super_key && !mods.alt
        };
        if primary && !mods.shift && key.eq_ignore_ascii_case("c") {
            if let Some(sel) = self.extract_timeline_selection() {
                self.pending_commands.push(AgentChatCommand::CopyText(sel));
            }
            return;
        }

        if mods.super_key || mods.alt {
            return;
        }
        if mods.ctrl {
            if key.eq_ignore_ascii_case("f") {
                self.search_open = true;
                self.search_focused = true;
                self.composer_focused = false;
                self.dirty = true;
            }
            return;
        }

        let step_px = self.scroll.config().line_height_px.max(1.0);
        let vp_h = self
            .last_layout
            .viewport_height
            .max(self.scroll.viewport_height())
            .max(step_px);
        let page_lines = ((vp_h - step_px * 2.0).max(step_px)) / step_px;
        let now = Instant::now();

        // Bottom-anchored scroll: positive line delta scrolls UP into older history,
        // negative line delta scrolls DOWN toward live bottom.
        match key {
            "/" => {
                self.search_open = true;
                self.search_focused = true;
                self.composer_focused = false;
                self.dirty = true;
            }
            "Escape" => {
                let mut changed = false;
                if self.timeline_selection.take().is_some() {
                    changed = true;
                }
                if self.search_open {
                    self.search_open = false;
                    self.search_input.clear();
                    changed = true;
                }
                if changed {
                    self.dirty = true;
                }
            }
            "i" | "Enter" | "Return" => {
                self.composer_focused = true;
                self.search_focused = false;
                self.dirty = true;
            }
            "PageUp" => {
                self.scroll_anchor_pin = None;
                if self.scroll.on_line_delta(page_lines, now) {
                    self.dirty = true;
                }
            }
            "PageDown" => {
                self.scroll_anchor_pin = None;
                if self.scroll.on_line_delta(-page_lines, now) {
                    if self.scroll.offset_px() <= LIVE_BOTTOM_EPS_PX {
                        self.unread_below = 0;
                    }
                    self.dirty = true;
                }
            }
            "k" | "ArrowUp" | "Up" => {
                self.scroll_anchor_pin = None;
                if self.scroll.on_line_delta(1.0, now) {
                    self.dirty = true;
                }
            }
            "j" | "ArrowDown" | "Down" => {
                self.scroll_anchor_pin = None;
                if self.scroll.on_line_delta(-1.0, now) {
                    if self.scroll.offset_px() <= LIVE_BOTTOM_EPS_PX {
                        self.unread_below = 0;
                    }
                    self.dirty = true;
                }
            }
            "Home" => {
                self.dirty |= self.scroll_to_edge(true);
            }
            "End" | "G" => {
                self.dirty |= self.scroll_to_edge(false);
            }
            "g" => {
                self.dirty |= self.scroll_to_edge(!mods.shift);
            }
            _ => {}
        }
    }

    fn handle_input(&mut self, event: SurfaceInput) {
        match event {
            SurfaceInput::PointerLeave => {
                self.scrollbar_dragging = false;
                self.composer_resizing = false;
                self.composer_dragging_sel = false;
                self.timeline_selecting = false;
                if self.hovered_hit.take().is_some() {
                    self.dirty = true;
                }
            }
            SurfaceInput::PointerMotion { x, y, .. } => {
                if self.composer_resizing {
                    let max_h = (self.size.1 * 0.55).max(COMPOSER_MIN_OVERRIDE_H);
                    let next_h = (self.composer_resize_start_h
                        + (self.composer_resize_start_y - y))
                        .clamp(COMPOSER_MIN_OVERRIDE_H, max_h);
                    if self
                        .composer_height_override
                        .is_none_or(|prev| (prev - next_h).abs() > 0.5)
                    {
                        self.composer_height_override = Some(next_h);
                        if self.composer_focused {
                            self.composer_scroll_to_caret = true;
                        }
                        self.dirty = true;
                    }
                } else if self.composer_dragging_sel {
                    let (max_cols, vline, vcol) = self.composer_visual_coords(x, y);
                    if self
                        .composer
                        .set_cursor_from_click(max_cols, vline, vcol, true)
                    {
                        self.ensure_composer_caret_visible();
                        self.dirty = true;
                    }
                } else if self.timeline_selecting {
                    if let (Some(anchor), Some(cur)) = (
                        self.timeline_select_anchor,
                        self.text_pos_at_timeline(x, y, true),
                    ) {
                        let next_sel = (cur != anchor).then_some(ChatTextSelection {
                            start: anchor,
                            end: cur,
                        });
                        if next_sel != self.timeline_selection {
                            self.timeline_selection = next_sel;
                            self.dirty = true;
                        }
                    }
                } else if self.scrollbar_dragging {
                    self.scrub_scrollbar(y);
                } else {
                    let next_hover = self
                        .cached_draw
                        .as_deref()
                        .and_then(|dl| dl.hit_test(x, y))
                        .map(str::to_owned);
                    if next_hover != self.hovered_hit {
                        self.hovered_hit = next_hover;
                        self.dirty = true;
                    }
                }
            }
            SurfaceInput::PointerButton {
                button: MouseButton::Left,
                pressed,
                x,
                y,
                mods,
            } => {
                if pressed {
                    self.handle_left_click(x, y, mods);
                } else {
                    if self.timeline_selecting && self.copy_on_select {
                        if let Some(text) = self.extract_timeline_selection() {
                            self.pending_commands
                                .push(AgentChatCommand::CopyPrimary(text));
                        }
                    }
                    self.scrollbar_dragging = false;
                    self.composer_resizing = false;
                    self.composer_dragging_sel = false;
                    self.timeline_selecting = false;
                }
            }
            SurfaceInput::PointerButton { .. } => {}
            SurfaceInput::Scroll { dy, x, y, .. } => {
                // Wheel over an overflowing multiline composer scrolls the composer itself;
                // otherwise scroll the chat timeline.
                if point_in_rect(x, y, self.last_composer_geom.input_rect)
                    && self.last_composer_geom.content_height
                        > self.last_composer_geom.viewport_height + 1.0
                {
                    self.composer_scroll_to_caret = false;
                    let line_h = self.last_composer_geom.line_h.max(14.0);
                    if self.composer.scroll_by(
                        -dy * line_h,
                        self.last_composer_geom.content_height,
                        self.last_composer_geom.viewport_height,
                    ) {
                        self.dirty = true;
                    }
                    return;
                }

                // `SurfaceInput::Scroll.dy` matches winit `LineDelta` (+dy = wheel UP toward
                // older history, -dy = wheel DOWN toward bottom). Because `self.scroll` uses
                // `ScrollAnchor::Bottom` (`offset_px == 0` at bottom, increasing upward), `+dy`
                // scrolls UP into history and `-dy` scrolls DOWN to the live bottom.
                self.scroll_anchor_pin = None;
                if self.scroll.on_line_delta(dy, Instant::now()) {
                    if self.scroll.offset_px() <= LIVE_BOTTOM_EPS_PX {
                        self.unread_below = 0;
                    }
                    self.dirty = true;
                }
            }
            SurfaceInput::Key {
                key,
                text,
                pressed: true,
                mods,
                ..
            } => {
                self.handle_key(&key, text.as_deref(), mods);
            }
            SurfaceInput::Key { pressed: false, .. } => {}
            SurfaceInput::ImePreedit { .. } => {}
            SurfaceInput::Paste(text) | SurfaceInput::ImeCommit { text } => {
                if self.search_focused {
                    let clean = sanitize_single_line_text(&text);
                    if !clean.is_empty() && self.search_input.insert_str(&clean) {
                        self.scroll_anchor_pin = None;
                        self.timeline_selection = None;
                        self.unread_below = 0;
                        self.dirty = true;
                    }
                } else {
                    let focus_changed = !self.composer_focused;
                    self.composer_focused = true;
                    self.timeline_selection = None;
                    let inserted = self.composer.insert_str(&text);
                    if inserted {
                        self.composer_error = None;
                        self.ensure_composer_caret_visible();
                    }
                    if focus_changed || inserted {
                        self.dirty = true;
                    }
                }
            }
        }
    }
}

impl SurfaceProvider for AgentChatProvider {
    fn surface_id(&self) -> SurfaceId {
        self.surface_id
    }

    fn meta(&self) -> &SurfaceMeta {
        &self.meta
    }

    fn handle_message(&mut self, msg: CompositorMessage) {
        match msg {
            CompositorMessage::Configure { configure, .. } => {
                let next_size = (configure.width.max(1.0), configure.height.max(1.0));
                if self.composer_focused
                    && ((next_size.0 - self.size.0).abs() > 0.5
                        || (next_size.1 - self.size.1).abs() > 0.5)
                {
                    self.composer_scroll_to_caret = true;
                }
                self.size = next_size;
                self.focused = configure.flags.focused;
                self.pending_ack = Some(configure.serial);
                self.dirty = true;
            }
            CompositorMessage::Focus { focused, .. } => {
                if self.focused != focused {
                    self.focused = focused;
                    if !focused {
                        self.scrollbar_dragging = false;
                        self.composer_resizing = false;
                        self.composer_dragging_sel = false;
                        self.timeline_selecting = false;
                    }
                    self.dirty = true;
                }
            }
            CompositorMessage::Visibility { visible, .. } => {
                if self.visible != visible {
                    self.visible = visible;
                    if !visible {
                        self.scrollbar_dragging = false;
                        self.composer_resizing = false;
                        self.composer_dragging_sel = false;
                        self.timeline_selecting = false;
                    } else if self.cached_draw.is_none() {
                        self.dirty = true;
                    }
                }
            }
            CompositorMessage::Input { event, .. } => {
                self.handle_input(event);
            }
            CompositorMessage::CloseRequested { .. } => {
                self.source.stop();
            }
        }
    }

    fn poll(&mut self, dt_secs: f32) -> Vec<SurfaceMessage> {
        let mut out = Vec::new();
        if !self.registered_emitted {
            self.registered_emitted = true;
            out.push(SurfaceMessage::Register {
                surface: self.surface_id,
                meta: self.meta.clone(),
            });
        }

        let (scroll_moved, _) = self.scroll.step_with_change(dt_secs);
        if scroll_moved {
            if self.scroll.offset_px() <= LIVE_BOTTOM_EPS_PX {
                self.unread_below = 0;
            }
            self.dirty = true;
        }

        if self.step_reveal_animations(dt_secs) {
            self.dirty = true;
        }

        if self.copied_flash_remaining_s > 0.0 && dt_secs.is_finite() && dt_secs > 0.0 {
            self.copied_flash_remaining_s = (self.copied_flash_remaining_s - dt_secs).max(0.0);
            if self.copied_flash_remaining_s <= 0.0 {
                self.copied_hit = None;
                self.dirty = true;
            }
        }

        let rebuilt = self.rebuild_if_dirty();
        if rebuilt || self.pending_ack.is_some() {
            self.commit_serial += 1;
            out.push(SurfaceMessage::Commit {
                surface: self.surface_id,
                serial: self.commit_serial,
                ack_configure: self.pending_ack.take(),
                committed_size: self.size,
                content_gen: self.content_gen,
            });
        }
        out
    }
}

#[cfg(test)]
mod tests {
    use fleet_client::FoldToolCall;
    use glyph_ui::UiHitBox;
    use glyph_wm::{WindowConfigure, WindowStateFlags};

    use super::*;

    fn test_binding() -> AgentChatBinding {
        AgentChatBinding {
            agent_name: "builder".to_owned(),
            host: Some("peer-1".to_owned()),
            harness: "claude".to_owned(),
            session_id: "sess-1".to_owned(),
        }
    }

    fn sample_fold() -> TranscriptFold {
        let mut fold = TranscriptFold::new();
        fold.harness = "claude".to_owned();
        fold.has_more_history = true;
        fold.generation = 1;
        fold.entries = vec![
            FoldEntry {
                id: 1,
                timestamp: "10:00:01".to_owned(),
                at: 0,
                seq: 0,
                abandoned: false,
                kind: FoldEntryKind::UserPrompt {
                    text: "Fix the Z-stack animation bug".to_owned(),
                    origin: Some("user".to_owned()),
                },
            },
            FoldEntry {
                id: 2,
                timestamp: "10:00:02".to_owned(),
                at: 100,
                seq: 0,
                abandoned: false,
                kind: FoldEntryKind::Thinking {
                    text: "Inspecting anim.rs fan-out".to_owned(),
                    redacted: false,
                },
            },
            FoldEntry {
                id: 3,
                timestamp: "10:00:03".to_owned(),
                at: 200,
                seq: 0,
                abandoned: false,
                kind: FoldEntryKind::ToolGroup {
                    category: FoldToolCategory::Edit,
                    calls: vec![
                        FoldToolCall {
                            call_id: "c1".to_owned(),
                            name: "Edit".to_owned(),
                            action: "edit".to_owned(),
                            category: FoldToolCategory::Edit,
                            target: "crates/glyph-host/src/anim.rs".to_owned(),
                            detail: "seed z fan-out".to_owned(),
                            status: FoldToolStatus::Ok,
                            output: Some("updated 12 lines".to_owned()),
                            ..FoldToolCall::default()
                        },
                        FoldToolCall {
                            call_id: "c2".to_owned(),
                            name: "Edit".to_owned(),
                            action: "edit".to_owned(),
                            category: FoldToolCategory::Edit,
                            target: "crates/glyph-host/src/drag/geometry.rs".to_owned(),
                            detail: "exclude z chips".to_owned(),
                            status: FoldToolStatus::Running,
                            output: None,
                            ..FoldToolCall::default()
                        },
                    ],
                },
            },
            FoldEntry {
                id: 4,
                timestamp: "10:00:04".to_owned(),
                at: 300,
                seq: 0,
                abandoned: false,
                kind: FoldEntryKind::ToolGroup {
                    category: FoldToolCategory::Command,
                    calls: vec![FoldToolCall {
                        call_id: "c3".to_owned(),
                        name: "Bash".to_owned(),
                        action: "bash".to_owned(),
                        category: FoldToolCategory::Command,
                        target: "cargo nextest run".to_owned(),
                        detail: String::new(),
                        status: FoldToolStatus::Error,
                        output: Some("1 test failed".to_owned()),
                        ..FoldToolCall::default()
                    }],
                },
            },
            FoldEntry {
                id: 5,
                timestamp: "10:00:05".to_owned(),
                at: 400,
                seq: 0,
                abandoned: false,
                kind: FoldEntryKind::AssistantText {
                    text: "Patched anim.rs and verified with nextest.".to_owned(),
                },
            },
            FoldEntry {
                id: 6,
                timestamp: "10:00:06".to_owned(),
                at: 500,
                seq: 0,
                abandoned: false,
                kind: FoldEntryKind::Notice {
                    text: "Context compacted".to_owned(),
                    omitted: false,
                    subtype: None,
                },
            },
        ];
        fold
    }

    fn make_provider_with_fold(fold: TranscriptFold) -> AgentChatProvider {
        AgentChatProvider::with_source(
            SurfaceId(42),
            test_binding(),
            FoldSource::Test {
                state: TranscriptFollowState::Live,
                loading_older: false,
                older_requests: 0,
                retry_requests: 0,
                fold: Box::new(fold),
            },
        )
    }

    fn click_at_mods(p: &mut AgentChatProvider, x: f32, y: f32, mods: Modifiers) {
        p.handle_message(CompositorMessage::Input {
            surface: SurfaceId(42),
            event: SurfaceInput::PointerButton {
                button: MouseButton::Left,
                pressed: true,
                x,
                y,
                mods,
            },
        });
        p.handle_message(CompositorMessage::Input {
            surface: SurfaceId(42),
            event: SurfaceInput::PointerButton {
                button: MouseButton::Left,
                pressed: false,
                x,
                y,
                mods,
            },
        });
    }

    fn send_key(p: &mut AgentChatProvider, key: &str, text: Option<&str>, mods: Modifiers) {
        p.handle_message(CompositorMessage::Input {
            surface: SurfaceId(42),
            event: SurfaceInput::Key {
                key: key.to_owned(),
                code: None,
                text: text.map(str::to_owned),
                pressed: true,
                repeat: false,
                mods,
            },
        });
    }

    fn click_at(p: &mut AgentChatProvider, x: f32, y: f32) {
        p.handle_message(CompositorMessage::Input {
            surface: SurfaceId(42),
            event: SurfaceInput::PointerButton {
                button: MouseButton::Left,
                pressed: true,
                x,
                y,
                mods: Modifiers::default(),
            },
        });
        p.handle_message(CompositorMessage::Input {
            surface: SurfaceId(42),
            event: SurfaceInput::PointerButton {
                button: MouseButton::Left,
                pressed: false,
                x,
                y,
                mods: Modifiers::default(),
            },
        });
    }

    #[test]
    fn fold_conversion_filter_chips_and_category_filtering() {
        let mut p = make_provider_with_fold(sample_fold());
        assert_eq!(p.meta().title, "builder@peer-1: chat");
        assert_eq!(p.meta().app_id, "chat");
        assert_eq!(p.meta().kind, ContentKind::UiTree);

        let proj = p.project_fold();
        assert_eq!(proj.blocks.len(), 6);
        assert_eq!(proj.connection_label, "Live");
        assert!(proj.has_older_history);

        // Verify category + status mapping on ToolGroup blocks.
        match &proj.blocks[2].kind {
            ChatBlockKind::ToolGroup {
                category,
                calls,
                expanded,
                ..
            } => {
                assert_eq!(*category, ChatToolCategory::Edit);
                assert!(!expanded);
                assert_eq!(calls.len(), 2);
                assert_eq!(calls[0].status, ChatToolStatus::Ok);
                assert_eq!(calls[1].status, ChatToolStatus::Running);
                assert!(!calls[0].expanded);
            }
            other => panic!("expected Edit ToolGroup, got {other:?}"),
        }
        match &proj.blocks[3].kind {
            ChatBlockKind::ToolGroup {
                category, calls, ..
            } => {
                assert_eq!(*category, ChatToolCategory::Command);
                assert_eq!(calls[0].status, ChatToolStatus::Error);
            }
            other => panic!("expected Command ToolGroup, got {other:?}"),
        }

        // Multi-select filter chips default ALL on: All (6), Talk (3), Think (1), Tools (3), Edits (2), Commands (1).
        let summary: Vec<(&str, usize, bool)> = proj
            .filters
            .iter()
            .map(|c| (c.id.as_str(), c.count, c.active))
            .collect();
        assert_eq!(
            summary,
            vec![
                ("all", 6, true),
                ("talk", 3, true),
                ("think", 1, true),
                ("tools", 3, true),
                ("edit", 2, true),
                ("command", 1, true),
            ]
        );

        // Plain click on "think" toggles ONLY Think off (Talk + Tools stay visible; All dims).
        p.test_min_content_height = 2000.0;
        p.test_hit_boxes = vec![
            UiHitBox {
                id: format!("{CHAT_FILTER_HIT_PREFIX}all"),
                rect: [10.0, 10.0, 40.0, 24.0],
            },
            UiHitBox {
                id: format!("{CHAT_FILTER_HIT_PREFIX}talk"),
                rect: [60.0, 10.0, 50.0, 24.0],
            },
            UiHitBox {
                id: format!("{CHAT_FILTER_HIT_PREFIX}think"),
                rect: [120.0, 10.0, 50.0, 24.0],
            },
            UiHitBox {
                id: format!("{CHAT_FILTER_HIT_PREFIX}tools"),
                rect: [180.0, 10.0, 50.0, 24.0],
            },
            UiHitBox {
                id: format!("{CHAT_FILTER_HIT_PREFIX}edit"),
                rect: [240.0, 10.0, 50.0, 24.0],
            },
        ];
        let _ = p.poll(0.0);
        p.scroll.scroll_to_top();
        assert!(!p.scroll.is_at_bottom());

        click_at(&mut p, 140.0, 20.0); // toggle Think OFF
        assert!(
            p.scroll.is_at_bottom(),
            "filter toggle must reset scroll to bottom"
        );
        let no_think = p.project_fold();
        assert_eq!(
            no_think.blocks.iter().map(|b| b.id).collect::<Vec<_>>(),
            vec![1, 3, 4, 5, 6]
        );
        assert!(
            !no_think.filters[0].active,
            "All chip dims when any filter is off"
        );

        // Plain click on "tools" hides ALL tool groups at once -> only Talk remains.
        click_at(&mut p, 200.0, 20.0);
        let talk_only = p.project_fold();
        assert_eq!(
            talk_only.blocks.iter().map(|b| b.id).collect::<Vec<_>>(),
            vec![1, 5, 6]
        );

        // Plain click on "edit" adds Edits back while Commands & Think stay off -> Talk + Edits combo!
        click_at(&mut p, 260.0, 20.0);
        let talk_plus_edits = p.project_fold();
        assert_eq!(
            talk_plus_edits
                .blocks
                .iter()
                .map(|b| b.id)
                .collect::<Vec<_>>(),
            vec![1, 3, 5, 6]
        );

        // Shift+Click on "edit" solos ONLY Edit ToolGroup; Shift+Click again restores All!
        let shift = Modifiers {
            shift: true,
            ..Modifiers::default()
        };
        click_at_mods(&mut p, 260.0, 20.0, shift);
        let solo_edit = p.project_fold();
        assert_eq!(
            solo_edit.blocks.iter().map(|b| b.id).collect::<Vec<_>>(),
            vec![3]
        );
        click_at_mods(&mut p, 260.0, 20.0, shift);
        assert_eq!(p.project_fold().blocks.len(), 6);
        assert!(p.filters.is_all_on());

        // Plain click on "all" restores everything after toggling Talk off.
        click_at(&mut p, 80.0, 20.0);
        assert_eq!(p.project_fold().blocks.len(), 3);
        click_at(&mut p, 25.0, 20.0);
        assert_eq!(p.project_fold().blocks.len(), 6);
    }

    #[test]
    fn fleet_and_sys_origin_classification_filters_and_default_collapse() {
        let mut fold = sample_fold();
        fold.entries.push(FoldEntry {
            id: 7,
            timestamp: "10:00:07".to_owned(),
            at: 600,
            seq: 0,
            abandoned: false,
            kind: FoldEntryKind::UserPrompt {
                text: "[from reviewer@workstation-1] Looks good to merge.".to_owned(),
                origin: Some("peer".to_owned()),
            },
        });
        fold.entries.push(FoldEntry {
            id: 8,
            timestamp: "10:00:08".to_owned(),
            at: 700,
            seq: 0,
            abandoned: false,
            kind: FoldEntryKind::UserPrompt {
                text: "<task-notification>\n<status>completed</status>\n<summary>Build lane finished</summary>\n</task-notification>".to_owned(),
                origin: Some("task-notification".to_owned()),
            },
        });
        fold.entries.push(FoldEntry {
            id: 9,
            timestamp: "10:00:09".to_owned(),
            at: 800,
            seq: 0,
            abandoned: false,
            kind: FoldEntryKind::UserPrompt {
                text: "The following is a <SYSTEM_MESSAGE> not actually sent by the user.\n<SYSTEM_MESSAGE>Compaction done</SYSTEM_MESSAGE>".to_owned(),
                origin: Some("system".to_owned()),
            },
        });

        let mut p = make_provider_with_fold(fold);
        let proj = p.project_fold();

        // Filter chips include Fleet (1), Sys (2), Think (1), Tools (3) while Talk stays strictly 3.
        let chip_ids: Vec<(&str, usize)> = proj
            .filters
            .iter()
            .map(|c| (c.id.as_str(), c.count))
            .collect();
        assert_eq!(
            chip_ids,
            vec![
                ("all", 9),
                ("talk", 3),
                ("fleet", 1),
                ("sys", 2),
                ("think", 1),
                ("tools", 3),
                ("edit", 2),
                ("command", 1),
            ]
        );

        // Peer block extracts sender and is expanded by default; Task & Sys default collapsed with summaries.
        match &proj.blocks[6].kind {
            ChatBlockKind::User {
                role: ChatPromptRole::Peer { sender },
                expanded,
                ..
            } => {
                assert_eq!(sender.as_deref(), Some("reviewer@workstation-1"));
                assert!(*expanded);
            }
            other => panic!("expected Peer block, got {other:?}"),
        }
        match &proj.blocks[7].kind {
            ChatBlockKind::User {
                role: ChatPromptRole::TaskNotification { summary },
                expanded,
                reveal,
                ..
            } => {
                assert!(summary.contains("completed"));
                assert!(summary.contains("Build lane finished"));
                assert!(!*expanded);
                assert_eq!(*reveal, 0.0);
            }
            other => panic!("expected TaskNotification block, got {other:?}"),
        }
        match &proj.blocks[8].kind {
            ChatBlockKind::User {
                role: ChatPromptRole::System { badge, summary },
                expanded,
                ..
            } => {
                assert!(badge.is_none());
                assert!(summary.contains("Compaction done"));
                assert!(!*expanded);
            }
            other => panic!("expected System block, got {other:?}"),
        }

        // Multi-select combinations: Talk+Fleet, solo Fleet, solo Sys.
        p.filters = ChatFilterSet {
            talk: true,
            fleet: true,
            ..ChatFilterSet::none()
        };
        assert_eq!(
            p.project_fold()
                .blocks
                .iter()
                .map(|b| b.id)
                .collect::<Vec<_>>(),
            vec![1, 5, 6, 7]
        );
        p.filters = ChatFilterSet::solo_state(ChatFilterAction::Fleet);
        assert_eq!(
            p.project_fold()
                .blocks
                .iter()
                .map(|b| b.id)
                .collect::<Vec<_>>(),
            vec![7]
        );
        p.filters = ChatFilterSet::solo_state(ChatFilterAction::Sys);
        assert_eq!(
            p.project_fold()
                .blocks
                .iter()
                .map(|b| b.id)
                .collect::<Vec<_>>(),
            vec![8, 9]
        );
    }

    #[test]
    fn expand_collapse_toggles_search_filtering_and_paste() {
        let mut p = make_provider_with_fold(sample_fold());
        p.test_hit_boxes = vec![
            UiHitBox {
                id: format!("{CHAT_TOGGLE_BLOCK_HIT_PREFIX}3"),
                rect: [10.0, 100.0, 200.0, 30.0],
            },
            UiHitBox {
                id: format!("{CHAT_TOGGLE_CALL_HIT_PREFIX}3:1"),
                rect: [10.0, 140.0, 200.0, 30.0],
            },
            UiHitBox {
                id: CHAT_SEARCH_CLEAR_HIT_ID.to_owned(),
                rect: [300.0, 10.0, 30.0, 24.0],
            },
        ];
        let _ = p.poll(0.0);

        // Toggle block 3 open, then call (3, 1) open, then block 3 closed.
        click_at(&mut p, 50.0, 110.0);
        let proj = p.project_fold();
        assert!(matches!(
            proj.blocks[2].kind,
            ChatBlockKind::ToolGroup { expanded: true, .. }
        ));
        click_at(&mut p, 50.0, 150.0);
        let proj = p.project_fold();
        match &proj.blocks[2].kind {
            ChatBlockKind::ToolGroup { calls, .. } => {
                assert!(!calls[0].expanded);
                assert!(calls[1].expanded);
            }
            _ => panic!("expected ToolGroup"),
        }
        click_at(&mut p, 50.0, 110.0);
        assert!(matches!(
            p.project_fold().blocks[2].kind,
            ChatBlockKind::ToolGroup {
                expanded: false,
                ..
            }
        ));

        // Open search via `/`, type mixed-case substring, verify case-insensitive filtering.
        send_key(&mut p, "/", Some("/"), Modifiers::default());
        assert!(p.search_open && p.search_focused);
        p.handle_message(CompositorMessage::Input {
            surface: SurfaceId(42),
            event: SurfaceInput::Paste("ANIM.RS".to_owned()),
        });
        assert_eq!(p.search_input.as_str(), "ANIM.RS");
        let searched = p.project_fold();
        // Matches Thinking ("Inspecting anim.rs"), ToolGroup Edit target ("anim.rs"), and Assistant ("Patched anim.rs").
        assert_eq!(searched.search_matches, 3);
        let ids: Vec<u64> = searched.blocks.iter().map(|b| b.id).collect();
        assert_eq!(ids, vec![2, 3, 5]);

        // Clear search via Escape.
        send_key(&mut p, "Escape", None, Modifiers::default());
        assert!(!p.search_open && !p.search_focused);
        assert!(p.search_input.is_empty());
        assert_eq!(p.project_fold().blocks.len(), 6);

        // Re-open search, edit with Backspace, then clear via `chat:search_clear`.
        send_key(&mut p, "/", Some("/"), Modifiers::default());
        send_key(&mut p, "x", Some("x"), Modifiers::default());
        send_key(&mut p, "y", Some("y"), Modifiers::default());
        send_key(&mut p, "Backspace", None, Modifiers::default());
        assert_eq!(p.search_input.as_str(), "x");
        let _ = p.poll(0.0);
        click_at(&mut p, 310.0, 20.0);
        assert!(!p.search_open && p.search_input.is_empty());
    }

    #[test]
    fn block_anchored_expand_and_collapse_keep_header_fixed_and_animate_to_zero_hz() {
        let mut fold = TranscriptFold::new();
        fold.harness = "claude".to_owned();
        fold.generation = 1;
        // Build a tall conversation so block 8 sits comfortably mid-scroll with content above and below.
        for i in 1..=20u64 {
            let kind = if i == 8 {
                FoldEntryKind::Thinking {
                    text: (0..18)
                        .map(|n| {
                            format!("Reasoning line {n} with enough text to expand significantly.")
                        })
                        .collect::<Vec<_>>()
                        .join("\n"),
                    redacted: false,
                }
            } else {
                FoldEntryKind::AssistantText {
                    text: format!("Message block {i}\nSecond line of content for block {i}."),
                }
            };
            fold.entries.push(FoldEntry {
                id: i,
                timestamp: format!("10:00:{i:02}"),
                at: (i as i64) * 100,
                seq: 0,
                abandoned: false,
                kind,
            });
        }

        let mut p = make_provider_with_fold(fold);
        let _ = p.poll(0.0);

        // Scroll so block 8 sits near the upper-middle of the viewport (plenty of content below).
        let top8 = p
            .last_block_tops
            .iter()
            .find(|&&(id, _)| id == 8)
            .expect("block 8 measured")
            .1;
        let max_s = p.scroll.max_scroll_px();
        assert!(max_s > 400.0, "expected tall conversation, max_s={max_s}");
        let start_view_top = (top8 - 120.0).clamp(0.0, max_s);
        let _ = p.scroll.set_offset_px(max_s - start_view_top);
        p.dirty = true;
        let _ = p.poll(0.0);

        let before_screen_y = p
            .last_block_tops
            .iter()
            .find(|&&(id, _)| id == 8)
            .unwrap()
            .1
            - p.scroll.view_top_px();
        let before_content_h = p.scroll.content_height();

        // Expand block 8: animates smoothly and keeps header locked at `before_screen_y` on every frame.
        p.toggle_block_expand(8);
        assert!(p.is_animating());
        let mut frames = 0usize;
        while p.is_animating() && frames < 120 {
            let _ = p.poll(1.0 / 60.0);
            let cur_screen_y = p
                .last_block_tops
                .iter()
                .find(|&&(id, _)| id == 8)
                .unwrap()
                .1
                - p.scroll.view_top_px();
            assert!(
                (cur_screen_y - before_screen_y).abs() <= 1.0,
                "expand frame {frames} moved block 8 header: before={before_screen_y}, cur={cur_screen_y}"
            );
            frames += 1;
        }
        assert!(!p.is_animating(), "expand animation must reach 0 Hz idle");
        assert!(p.scroll.content_height() > before_content_h + 100.0);
        assert!(p.poll(1.0 / 60.0).is_empty(), "settled expand must be 0 Hz");

        // Collapse block 8: content below glides back up while block 8's header stays pinned (NO falling down!).
        p.toggle_block_expand(8);
        assert!(p.is_animating());
        frames = 0;
        while p.is_animating() && frames < 120 {
            let _ = p.poll(1.0 / 60.0);
            let cur_screen_y = p
                .last_block_tops
                .iter()
                .find(|&&(id, _)| id == 8)
                .unwrap()
                .1
                - p.scroll.view_top_px();
            assert!(
                (cur_screen_y - before_screen_y).abs() <= 1.0,
                "collapse frame {frames} moved block 8 header: before={before_screen_y}, cur={cur_screen_y}"
            );
            frames += 1;
        }
        assert!(!p.is_animating(), "collapse animation must reach 0 Hz idle");
        assert!((p.scroll.content_height() - before_content_h).abs() <= 1.0);
        assert!(
            p.poll(1.0 / 60.0).is_empty(),
            "settled collapse must be 0 Hz"
        );
    }

    #[test]
    fn composer_editor_mode_multiline_undo_send_toggle_and_waiting_hint() {
        let mut p = make_provider_with_fold(sample_fold());
        p.update_agent_status("WAIT", [0.95, 0.68, 0.18, 1.0], true, "claude");
        assert!(p.waiting);
        assert_eq!(
            WAITING_PROMPT_HINT,
            "Waiting on prompt — press Mod+Z to answer in terminal"
        );

        p.test_hit_boxes = vec![
            UiHitBox {
                id: CHAT_JUMP_TERMINAL_HIT_ID.to_owned(),
                rect: [10.0, 40.0, 300.0, 28.0],
            },
            UiHitBox {
                id: format!("{CHAT_LINK_HIT_PREFIX}https://example.com/pr/1"),
                rect: [10.0, 80.0, 200.0, 20.0],
            },
            UiHitBox {
                id: CHAT_LOAD_OLDER_HIT_ID.to_owned(),
                rect: [10.0, 110.0, 120.0, 24.0],
            },
            UiHitBox {
                id: CHAT_COMPOSER_HIT_ID.to_owned(),
                rect: [10.0, 540.0, 600.0, 44.0],
            },
            UiHitBox {
                id: CHAT_SEND_HIT_ID.to_owned(),
                rect: [620.0, 540.0, 80.0, 44.0],
            },
        ];
        let _ = p.poll(0.0);

        // Clicking Waiting cue emits JumpToTerminal (no approve/deny RPCs!).
        click_at(&mut p, 50.0, 50.0);
        assert_eq!(
            p.take_host_commands(),
            vec![AgentChatCommand::JumpToTerminal]
        );

        // Clicking link emits OpenLink.
        click_at(&mut p, 50.0, 90.0);
        assert_eq!(
            p.take_host_commands(),
            vec![AgentChatCommand::OpenLink(
                "https://example.com/pr/1".to_owned()
            )]
        );

        // Clicking load older requests an older page once.
        click_at(&mut p, 50.0, 120.0);
        if let FoldSource::Test {
            older_requests,
            loading_older,
            ..
        } = &p.source
        {
            assert_eq!(*older_requests, 1);
            assert!(*loading_older);
        }

        // Default editor-style (`composer_enter_to_send == false`): Enter inserts newline,
        // Ctrl+Enter sends, Ctrl+Z undoes.
        p.set_send_error(Some("previous error".to_owned()));
        click_at(&mut p, 100.0, 560.0);
        assert!(p.composer_focused);
        send_key(&mut p, "h", Some("h"), Modifiers::default());
        send_key(&mut p, "i", Some("i"), Modifiers::default());
        p.handle_message(CompositorMessage::Input {
            surface: SurfaceId(42),
            event: SurfaceInput::Paste(" there".to_owned()),
        });
        assert_eq!(p.composer.as_str(), "hi there");
        assert!(p.composer_error.is_none());

        send_key(&mut p, "Enter", None, Modifiers::default());
        assert!(p.take_host_commands().is_empty());
        assert_eq!(p.composer.as_str(), "hi there\n");

        send_key(&mut p, "x", Some("x"), Modifiers::default());
        assert_eq!(p.composer.as_str(), "hi there\nx");
        assert!(p.can_undo());
        send_key(
            &mut p,
            "z",
            None,
            Modifiers {
                ctrl: true,
                ..Modifiers::default()
            },
        );
        assert_eq!(p.composer.as_str(), "hi there\n");

        send_key(
            &mut p,
            "Enter",
            None,
            Modifiers {
                ctrl: true,
                ..Modifiers::default()
            },
        );
        assert_eq!(
            p.take_host_commands(),
            vec![AgentChatCommand::SendMessage {
                agent: "builder".to_owned(),
                host: Some("peer-1".to_owned()),
                text: "hi there".to_owned(),
            }]
        );
        assert!(p.composer.is_empty());

        // Toggle `chat_enter_to_send = true`: Shift+Enter inserts newline, Enter sends.
        p.set_chat_preferences(true, false, true);
        send_key(&mut p, "o", Some("o"), Modifiers::default());
        send_key(&mut p, "k", Some("k"), Modifiers::default());
        send_key(
            &mut p,
            "Enter",
            None,
            Modifiers {
                shift: true,
                ..Modifiers::default()
            },
        );
        assert!(p.take_host_commands().is_empty());
        assert_eq!(p.composer.as_str(), "ok\n");
        send_key(&mut p, "Enter", None, Modifiers::default());
        assert_eq!(
            p.take_host_commands(),
            vec![AgentChatCommand::SendMessage {
                agent: "builder".to_owned(),
                host: Some("peer-1".to_owned()),
                text: "ok".to_owned(),
            }]
        );

        // Paste while unfocused focuses composer and preserves newlines; clicking Send submits it.
        send_key(&mut p, "Escape", None, Modifiers::default());
        assert!(!p.composer_focused);
        p.handle_message(CompositorMessage::Input {
            surface: SurfaceId(42),
            event: SurfaceInput::Paste("line 1\nline 2".to_owned()),
        });
        assert!(p.composer_focused);
        assert_eq!(p.composer.as_str(), "line 1\nline 2");
        click_at(&mut p, 640.0, 560.0);
        assert_eq!(
            p.take_host_commands(),
            vec![AgentChatCommand::SendMessage {
                agent: "builder".to_owned(),
                host: Some("peer-1".to_owned()),
                text: "line 1\nline 2".to_owned(),
            }]
        );
    }

    #[test]
    fn timeline_drag_selection_copy_chips_and_jump_to_latest_unread() {
        let mut fold = sample_fold();
        fold.entries[4] = FoldEntry {
            id: 5,
            timestamp: "10:00:05".to_owned(),
            at: 400,
            seq: 0,
            abandoned: false,
            kind: FoldEntryKind::AssistantText {
                text: "Run this command:\n```bash\ncargo test --workspace\n```".to_owned(),
            },
        };
        let mut p = make_provider_with_fold(fold);
        p.set_chat_preferences(false, true, true);
        let _ = p.poll(0.0);

        // 1. Copy code fence chip emits CopyText with raw code content and shows Copied flash until settled.
        let code_copy_id = p
            .last_copy_snippets
            .keys()
            .find(|k| k.starts_with(CHAT_COPY_CODE_HIT_PREFIX))
            .cloned()
            .expect("code fence copy snippet emitted");
        let code_copy_rect = p
            .ui_draw_list()
            .unwrap()
            .hit_boxes
            .iter()
            .find(|hb| hb.id == code_copy_id)
            .expect("code copy hit box")
            .rect;
        click_at(
            &mut p,
            code_copy_rect[0] + code_copy_rect[2] * 0.5,
            code_copy_rect[1] + code_copy_rect[3] * 0.5,
        );
        assert_eq!(
            p.take_host_commands(),
            vec![AgentChatCommand::CopyText(
                "cargo test --workspace".to_owned()
            )]
        );
        assert_eq!(p.copied_hit.as_deref(), Some(code_copy_id.as_str()));
        assert!(p.is_animating());
        let _ = p.poll(COPIED_FLASH_SECS + 0.1);
        assert!(p.copied_hit.is_none());
        assert!(!p.is_animating());

        // 2. Drag selection across a selectable line copies via CopyPrimary and copy_active_selection.
        let target_line = p
            .last_selectable_lines
            .iter()
            .find(|l| l.text.contains("Fix the Z-stack"))
            .cloned()
            .expect("human prompt selectable line");
        let screen_y = p.last_layout.list_rect[1] + target_line.content_y - p.scroll.view_top_px()
            + target_line.height * 0.5;
        let x0 = target_line.x + 1.0;
        let x1 = target_line.x + target_line.char_advance * 15.0;
        p.handle_message(CompositorMessage::Input {
            surface: SurfaceId(42),
            event: SurfaceInput::PointerButton {
                button: MouseButton::Left,
                pressed: true,
                x: x0,
                y: screen_y,
                mods: Modifiers::default(),
            },
        });
        p.handle_message(CompositorMessage::Input {
            surface: SurfaceId(42),
            event: SurfaceInput::PointerMotion {
                x: x1,
                y: screen_y,
                mods: Modifiers::default(),
            },
        });
        p.handle_message(CompositorMessage::Input {
            surface: SurfaceId(42),
            event: SurfaceInput::PointerButton {
                button: MouseButton::Left,
                pressed: false,
                x: x1,
                y: screen_y,
                mods: Modifiers::default(),
            },
        });
        let selected = p
            .copy_active_selection()
            .expect("active timeline selection");
        assert!(
            selected.starts_with("Fix the"),
            "unexpected selection: {selected:?}"
        );
        assert_eq!(
            p.take_host_commands(),
            vec![AgentChatCommand::CopyPrimary(selected)]
        );

        // Escape clears timeline selection.
        send_key(&mut p, "Escape", None, Modifiers::default());
        assert!(p.copy_active_selection().is_none());

        // 3. Unread counter + Jump to latest pill when scrolled up and new message arrives.
        p.test_min_content_height = 2400.0;
        p.dirty = true;
        let _ = p.poll(0.0);
        p.scroll.scroll_to_top();
        p.dirty = true;
        let _ = p.poll(0.0);

        if let FoldSource::Test { fold, .. } = &mut p.source {
            fold.entries.push(FoldEntry {
                id: 99,
                timestamp: "10:00:59".to_owned(),
                at: 999,
                seq: 0,
                abandoned: false,
                kind: FoldEntryKind::AssistantText {
                    text: "Fresh reply while scrolled up".to_owned(),
                },
            });
            fold.generation += 1;
        }
        let _ = p.poll(0.0);
        assert_eq!(p.unread_below, 1);
        let jump_rect = p
            .ui_draw_list()
            .unwrap()
            .hit_boxes
            .iter()
            .find(|hb| hb.id == CHAT_JUMP_LATEST_HIT_ID)
            .expect("jump-to-latest pill visible")
            .rect;
        click_at(
            &mut p,
            jump_rect[0] + jump_rect[2] * 0.5,
            jump_rect[1] + jump_rect[3] * 0.5,
        );
        assert_eq!(p.unread_below, 0);
        assert!(p.scroll.is_at_bottom());
    }

    #[test]
    fn scroll_direction_bottom_anchor_append_and_zero_hz_settle() {
        let mut p = make_provider_with_fold(sample_fold());
        p.test_min_content_height = 2400.0;
        p.handle_message(CompositorMessage::Configure {
            surface: SurfaceId(42),
            configure: WindowConfigure {
                serial: ConfigureSerial(7),
                width: 800.0,
                height: 600.0,
                depth: 0.0,
                flags: WindowStateFlags {
                    focused: true,
                    ..WindowStateFlags::default()
                },
            },
        });
        let first_msgs = p.poll(0.0);
        assert!(first_msgs
            .iter()
            .any(|m| matches!(m, SurfaceMessage::Register { .. })));
        assert!(first_msgs.iter().any(|m| matches!(
            m,
            SurfaceMessage::Commit {
                ack_configure: Some(ConfigureSerial(7)),
                committed_size,
                ..
            } if *committed_size == (800.0, 600.0)
        )));
        assert!(p.ui_draw_list().is_some());
        assert!(p.scroll.is_at_bottom());
        assert!(!p.is_animating());

        // Idle poll with no changes emits zero messages (0 Hz idle).
        assert!(p.poll(1.0 / 60.0).is_empty());

        // Wheel UP (+3.0 lines) scrolls UP into history (increases bottom-anchored offset_px).
        p.handle_message(CompositorMessage::Input {
            surface: SurfaceId(42),
            event: SurfaceInput::Scroll {
                dx: 0.0,
                dy: 3.0,
                x: 200.0,
                y: 200.0,
                mods: Modifiers::default(),
            },
        });
        assert!(p.is_animating());
        assert!(p.scroll.offset_px() > 0.0);

        // Step until settled; must emit Commit while moving, then reach 0 Hz idle.
        let mut frames = 0usize;
        while p.is_animating() && frames < 120 {
            let msgs = p.poll(1.0 / 60.0);
            assert!(
                msgs.iter()
                    .any(|m| matches!(m, SurfaceMessage::Commit { .. })),
                "animating scroll frame {frames} must commit"
            );
            frames += 1;
        }
        assert!(!p.is_animating(), "scroll must settle cleanly");
        assert!(p.poll(1.0 / 60.0).is_empty(), "settled scroll must be 0 Hz");
        let saved_view_top = p.scroll.view_top_px();
        assert!(!p.scroll.is_at_bottom());

        // While scrolled up reading history, appending live content locks view_top_px in place.
        p.test_min_content_height = 2700.0;
        if let FoldSource::Test { fold, .. } = &mut p.source {
            fold.entries.push(FoldEntry {
                id: 7,
                timestamp: "10:00:07".to_owned(),
                at: 600,
                seq: 0,
                abandoned: false,
                kind: FoldEntryKind::AssistantText {
                    text: "New streaming reply".to_owned(),
                },
            });
            fold.generation += 1;
        }
        let msgs = p.poll(1.0 / 60.0);
        assert!(msgs
            .iter()
            .any(|m| matches!(m, SurfaceMessage::Commit { .. })));
        assert!(
            (p.scroll.view_top_px() - saved_view_top).abs() < 1.0,
            "reading older history must stay locked on live append: before={saved_view_top}, after={}",
            p.scroll.view_top_px()
        );

        // Jump to bottom (`G`), then new content auto-follows at bottom!
        send_key(&mut p, "G", Some("G"), Modifiers::default());
        assert!(p.scroll.is_at_bottom());
        let _ = p.poll(0.0);
        p.test_min_content_height = 3000.0;
        if let FoldSource::Test { fold, .. } = &mut p.source {
            fold.generation += 1;
        }
        let _ = p.poll(0.0);
        assert!(p.scroll.is_at_bottom());
        assert!((p.scroll.view_top_px() - p.scroll.max_scroll_px()).abs() < 0.5);
    }

    #[test]
    fn offline_constructor_theme_sync_hover_and_scrollbar_drag() {
        let wake: Wake = Arc::new(|| {});
        let binding = test_binding();
        assert_eq!(
            binding.transcript_target(),
            TranscriptTarget::Agent {
                name: "builder".to_owned(),
                host: Some("peer-1".to_owned()),
            }
        );
        let session_binding = AgentChatBinding {
            agent_name: String::new(),
            host: None,
            harness: "agy".to_owned(),
            session_id: "sess-99".to_owned(),
        };
        assert_eq!(
            session_binding.transcript_target(),
            TranscriptTarget::Session {
                session_id: "sess-99".to_owned(),
                host: None,
            }
        );

        let mut offline = AgentChatProvider::new(SurfaceId(77), binding.clone(), None, None, wake);
        assert_eq!(offline.binding(), &binding);
        assert_eq!(offline.project_fold().connection_label, "Offline");

        // sync_theme rebuilds cached UiDrawList immediately and updates font_px.
        let custom_theme = ThemeTokens {
            font_px: 16.0,
            ..ThemeTokens::default()
        };
        offline.sync_theme(&custom_theme);
        assert!(offline.ui_draw_list().is_some());
        assert_eq!(offline.font_px, 16.0);

        // Hover tracking + scrollbar drag via PointerMotion / PointerButton / PointerLeave.
        offline.test_min_content_height = 2400.0;
        offline.test_hit_boxes = vec![
            UiHitBox {
                id: CHAT_SEARCH_HIT_ID.to_owned(),
                rect: [20.0, 20.0, 80.0, 24.0],
            },
            UiHitBox {
                id: CHAT_SCROLLBAR_HIT_ID.to_owned(),
                rect: [788.0, 0.0, 12.0, 600.0],
            },
        ];
        offline.dirty = true;
        let _ = offline.poll(0.0);

        // Motion onto search hit box marks dirty once; repeat motion inside same box is a no-op.
        offline.handle_message(CompositorMessage::Input {
            surface: SurfaceId(77),
            event: SurfaceInput::PointerMotion {
                x: 40.0,
                y: 30.0,
                mods: Modifiers::default(),
            },
        });
        assert_eq!(offline.hovered_hit.as_deref(), Some(CHAT_SEARCH_HIT_ID));
        assert!(offline.dirty);
        let _ = offline.poll(0.0);
        assert!(!offline.dirty);
        offline.handle_message(CompositorMessage::Input {
            surface: SurfaceId(77),
            event: SurfaceInput::PointerMotion {
                x: 45.0,
                y: 32.0,
                mods: Modifiers::default(),
            },
        });
        assert!(!offline.dirty, "motion within same hit box must stay clean");

        // PointerLeave clears hovered_hit and marks dirty.
        offline.handle_message(CompositorMessage::Input {
            surface: SurfaceId(77),
            event: SurfaceInput::PointerLeave,
        });
        assert!(offline.hovered_hit.is_none());
        assert!(offline.dirty);
        let _ = offline.poll(0.0);

        // Press scrollbar near top -> starts dragging and jumps scroll toward top; drag down -> moves toward bottom.
        offline.handle_message(CompositorMessage::Input {
            surface: SurfaceId(77),
            event: SurfaceInput::PointerButton {
                button: MouseButton::Left,
                pressed: true,
                x: 792.0,
                y: 20.0,
                mods: Modifiers::default(),
            },
        });
        assert!(offline.scrollbar_dragging);
        let top_view = offline.scroll.view_top_px();
        assert!(top_view < 200.0, "expected jump near top, got {top_view}");

        offline.handle_message(CompositorMessage::Input {
            surface: SurfaceId(77),
            event: SurfaceInput::PointerMotion {
                x: 792.0,
                y: 560.0,
                mods: Modifiers::default(),
            },
        });
        assert!(
            offline.scroll.view_top_px() > top_view + 500.0,
            "dragging scrollbar down must advance view_top_px toward bottom"
        );

        offline.handle_message(CompositorMessage::Input {
            surface: SurfaceId(77),
            event: SurfaceInput::PointerButton {
                button: MouseButton::Left,
                pressed: false,
                x: 792.0,
                y: 560.0,
                mods: Modifiers::default(),
            },
        });
        assert!(!offline.scrollbar_dragging);
    }

    #[test]
    fn alt_chord_does_not_insert_into_composer_on_non_macos() {
        let mut input = TextInputState::default();
        let mods = Modifiers {
            alt: true,
            ..Modifiers::default()
        };
        let changed = AgentChatProvider::edit_text_input(&mut input, "f", Some("f"), mods);
        if cfg!(target_os = "macos") {
            assert!(changed);
            assert_eq!(input.as_str(), "f");
        } else {
            assert!(!changed);
            assert!(input.is_empty());
        }
    }

    #[test]
    fn focused_composer_wheel_scroll_sticks_ctrl_v_requests_paste_and_soft_wrap_selection_copies_cleanly(
    ) {
        // D2: Wheel scroll inside a focused overflowing composer must stick across rebuilds,
        // while subsequent typing brings the caret back into view.
        let mut p = make_provider_with_fold(sample_fold());
        let _ = p.poll(0.0);
        let lines = (1..=14)
            .map(|i| format!("composer line {i}"))
            .collect::<Vec<_>>()
            .join("\n");
        p.handle_message(CompositorMessage::Input {
            surface: SurfaceId(42),
            event: SurfaceInput::Paste(lines),
        });
        assert!(p.composer_focused);
        let _ = p.poll(0.0);
        let before_scroll = p.composer.scroll_px();
        assert!(
            before_scroll > 0.0,
            "14-line composer should scroll to caret at bottom"
        );

        let ir = p.last_composer_geom.input_rect;
        p.handle_message(CompositorMessage::Input {
            surface: SurfaceId(42),
            event: SurfaceInput::Scroll {
                dx: 0.0,
                dy: 3.0,
                x: ir[0] + 20.0,
                y: ir[1] + 20.0,
                mods: Modifiers::default(),
            },
        });
        let after_event = p.composer.scroll_px();
        assert!(
            after_event < before_scroll - 1.0,
            "wheel up inside composer must decrease scroll_px ({before_scroll} -> {after_event})"
        );
        let _ = p.poll(0.0);
        assert!(
            (p.composer.scroll_px() - after_event).abs() < 0.5,
            "focused composer wheel scroll must NOT snap back on rebuild (after_event={after_event}, after_rebuild={})",
            p.composer.scroll_px()
        );

        // Typing restores caret visibility.
        send_key(&mut p, "!", Some("!"), Modifiers::default());
        let _ = p.poll(0.0);
        assert!(
            p.composer.scroll_px() > after_event + 1.0,
            "typing in scrolled-up composer must bring caret back into view"
        );

        // D5: Ctrl+V (non-macOS) / Cmd+V (macOS) in focused composer emits RequestPaste.
        let primary_mods = if cfg!(target_os = "macos") {
            Modifiers {
                super_key: true,
                ..Modifiers::default()
            }
        } else {
            Modifiers {
                ctrl: true,
                ..Modifiers::default()
            }
        };
        send_key(&mut p, "v", None, primary_mods);
        assert_eq!(p.take_host_commands(), vec![AgentChatCommand::RequestPaste]);

        // D4: Soft-wrapped long shell command in code fence copies byte-identical (0 phantom newlines),
        // and word-wrapped prose restores spaces instead of hard newlines.
        let long_cmd = "cargo nextest run --workspace --all-targets --no-fail-fast --status-level=pass --final-status-level=slow --test-threads=1 --exact some_super_long_command_identifier_that_spans_multiple_lines";
        let long_prose = "alpha beta gamma delta epsilon zeta eta theta iota kappa lambda mu nu xi omicron pi rho sigma tau upsilon phi chi psi omega";
        let mut fold = TranscriptFold::new();
        fold.generation = 1;
        fold.entries = vec![FoldEntry {
            id: 10,
            timestamp: "10:01:00".to_owned(),
            at: 0,
            seq: 0,
            abandoned: false,
            kind: FoldEntryKind::AssistantText {
                text: format!("{long_prose}\n\n```sh\n{long_cmd}\n```"),
            },
        }];
        let mut p2 = make_provider_with_fold(fold);
        p2.size = (360.0, 600.0);
        let _ = p2.poll(0.0);

        let code_indices: Vec<usize> = p2
            .last_selectable_lines
            .iter()
            .enumerate()
            .filter(|(_, l)| {
                l.text.contains("cargo nextest")
                    || l.join_prev == ChatLineJoin::None
                    || l.text.contains("spans_multiple_lines")
            })
            .map(|(i, _)| i)
            .collect();
        assert!(
            code_indices.len() >= 2,
            "long shell command must wrap across >= 2 visual lines"
        );
        let first_code = &p2.last_selectable_lines[*code_indices.first().unwrap()];
        let last_code = &p2.last_selectable_lines[*code_indices.last().unwrap()];
        p2.timeline_selection = Some(ChatTextSelection {
            start: ChatTextPos {
                block_id: first_code.block_id,
                line_idx: first_code.line_idx,
                char_col: 0,
            },
            end: ChatTextPos {
                block_id: last_code.block_id,
                line_idx: last_code.line_idx,
                char_col: last_code.text.chars().count(),
            },
        });
        let copied_code = p2.extract_timeline_selection().expect("copied code");
        assert_eq!(copied_code, long_cmd);

        let prose_indices: Vec<usize> = p2
            .last_selectable_lines
            .iter()
            .enumerate()
            .take_while(|(_, l)| !l.text.contains("cargo nextest"))
            .map(|(i, _)| i)
            .collect();
        assert!(prose_indices.len() >= 2, "long prose must wrap");
        let first_p = &p2.last_selectable_lines[*prose_indices.first().unwrap()];
        let last_p = &p2.last_selectable_lines[*prose_indices.last().unwrap()];
        p2.timeline_selection = Some(ChatTextSelection {
            start: ChatTextPos {
                block_id: first_p.block_id,
                line_idx: first_p.line_idx,
                char_col: 0,
            },
            end: ChatTextPos {
                block_id: last_p.block_id,
                line_idx: last_p.line_idx,
                char_col: last_p.text.chars().count(),
            },
        });
        let copied_prose = p2.extract_timeline_selection().expect("copied prose");
        assert_eq!(copied_prose, long_prose);

        // J12: Clicking into composer clears any active timeline selection.
        let comp_rect = p2
            .ui_draw_list()
            .unwrap()
            .hit_boxes
            .iter()
            .find(|hb| hb.id == CHAT_COMPOSER_HIT_ID)
            .expect("composer hit box")
            .rect;
        click_at(
            &mut p2,
            comp_rect[0] + 10.0,
            comp_rect[1] + comp_rect[3] * 0.5,
        );
        assert!(p2.timeline_selection.is_none());
    }

    #[test]
    fn reconciler_sys_notices_human_source_subagent_retry_and_per_pane_font_zoom() {
        let mut fold = TranscriptFold::new();
        fold.harness = "agy".to_owned();
        fold.generation = 1;
        fold.entries = vec![
            FoldEntry {
                id: 1,
                timestamp: "11:00:01".to_owned(),
                at: 10,
                seq: 0,
                abandoned: false,
                kind: FoldEntryKind::UserPrompt {
                    text: "[from a person on tablet-1]\nShip the chat polish.".to_owned(),
                    origin: Some("human".to_owned()),
                },
            },
            FoldEntry {
                id: 2,
                timestamp: "11:00:02".to_owned(),
                at: 20,
                seq: 0,
                abandoned: false,
                kind: FoldEntryKind::UserPrompt {
                    text: "Subagent finished the lint sweep.".to_owned(),
                    origin: Some("peer".to_owned()),
                },
            },
            FoldEntry {
                id: 3,
                timestamp: "11:00:03".to_owned(),
                at: 30,
                seq: 0,
                abandoned: false,
                kind: FoldEntryKind::UserPrompt {
                    text: "[from reconciler@hub-1] Check-in: task budget".to_owned(),
                    origin: Some("peer".to_owned()),
                },
            },
            FoldEntry {
                id: 4,
                timestamp: "11:00:04".to_owned(),
                at: 40,
                seq: 0,
                abandoned: false,
                kind: FoldEntryKind::Notice {
                    text: "# Context summary\nAll prior steps preserved.".to_owned(),
                    omitted: false,
                    subtype: Some("compact_summary".to_owned()),
                },
            },
            FoldEntry {
                id: 5,
                timestamp: "11:00:05".to_owned(),
                at: 50,
                seq: 0,
                abandoned: false,
                kind: FoldEntryKind::Thinking {
                    text: "[redacted thinking]".to_owned(),
                    redacted: true,
                },
            },
        ];

        let mut p = make_provider_with_fold(fold);
        let proj = p.project_fold();
        assert_eq!(proj.blocks.len(), 5);

        // 1. Human `[from a person on tablet-1]` extracts host label and strips redundant prefix.
        match &proj.blocks[0].kind {
            ChatBlockKind::User {
                text,
                origin,
                role: ChatPromptRole::Human,
                ..
            } => {
                assert_eq!(origin.as_deref(), Some("tablet-1"));
                assert_eq!(text, "Ship the chat polish.");
            }
            other => panic!("expected Human block, got {other:?}"),
        }

        // 2. `agy` `origin: "peer"` without `[from ...]` badges cleanly as `"subagent"`.
        match &proj.blocks[1].kind {
            ChatBlockKind::User {
                role: ChatPromptRole::Peer { sender },
                ..
            } => assert_eq!(sender.as_deref(), Some("subagent")),
            other => panic!("expected Peer subagent block, got {other:?}"),
        }

        // 3. Reconciler prompt classifies under `Sys` with `SYS · reconciler` badge, collapsed.
        match &proj.blocks[2].kind {
            ChatBlockKind::User {
                role: ChatPromptRole::System { badge, summary },
                expanded,
                ..
            } => {
                assert_eq!(badge.as_deref(), Some("SYS · reconciler"));
                assert!(summary.contains("Check-in"));
                assert!(!*expanded);
            }
            other => panic!("expected reconciler System block, got {other:?}"),
        }

        // 4. `compact_summary` notice projects to collapsible `SYS · compact` card filtered under `Sys`.
        match &proj.blocks[3].kind {
            ChatBlockKind::User {
                role: ChatPromptRole::System { badge, .. },
                expanded,
                ..
            } => {
                assert_eq!(badge.as_deref(), Some("SYS · compact"));
                assert!(!*expanded);
            }
            other => panic!("expected compact_summary System block, got {other:?}"),
        }

        // 5. Redacted thinking carries `redacted: true` and stays unexpanded.
        assert!(matches!(
            proj.blocks[4].kind,
            ChatBlockKind::Thinking {
                redacted: true,
                expanded: false,
                ..
            }
        ));

        // Sys filter contains BOTH reconciler (3) and compact_summary (4); Fleet contains ONLY subagent (2).
        p.filters = ChatFilterSet::solo_state(ChatFilterAction::Sys);
        assert_eq!(
            p.project_fold()
                .blocks
                .iter()
                .map(|b| b.id)
                .collect::<Vec<_>>(),
            vec![3, 4]
        );
        p.filters = ChatFilterSet::solo_state(ChatFilterAction::Fleet);
        assert_eq!(
            p.project_fold()
                .blocks
                .iter()
                .map(|b| b.id)
                .collect::<Vec<_>>(),
            vec![2]
        );
        p.filters = ChatFilterSet::all();

        // 6. Terminal stream Error exposes `CHAT_RETRY_HIT_ID`; clicking it triggers `retry_stream`.
        if let FoldSource::Test { state, .. } = &mut p.source {
            *state = TranscriptFollowState::Error("stream closed".to_owned());
        }
        let _ = p.poll(0.0);
        let retry_hb = p
            .ui_draw_list()
            .unwrap()
            .hit_boxes
            .iter()
            .find(|h| h.id == CHAT_RETRY_HIT_ID)
            .expect("CHAT_RETRY_HIT_ID must appear when stream is in Error state")
            .rect;
        click_at(
            &mut p,
            retry_hb[0] + retry_hb[2] * 0.5,
            retry_hb[1] + retry_hb[3] * 0.5,
        );
        if let FoldSource::Test {
            state,
            retry_requests,
            ..
        } = &p.source
        {
            assert_eq!(*retry_requests, 1);
            assert_eq!(*state, TranscriptFollowState::Connecting);
        }

        // 7. Per-pane font zoom clamps cleanly, survives `sync_theme`, and resets with `None`.
        let base_px = p.effective_font_px();
        assert_eq!(p.font_px_override(), None);
        assert!(p.set_font_px_override(Some(18.0)));
        assert_eq!(p.font_px_override(), Some(18.0));
        assert_eq!(p.effective_font_px(), 18.0);
        let other_theme = ThemeTokens {
            font_px: 12.0,
            ..ThemeTokens::default()
        };
        p.sync_theme(&other_theme);
        assert_eq!(
            p.effective_font_px(),
            18.0,
            "sync_theme must preserve explicit per-pane font_px_override"
        );
        assert!(p.set_font_px_override(Some(99.0)));
        assert_eq!(p.effective_font_px(), CHAT_MAX_FONT_PX);
        assert!(p.set_font_px_override(None));
        assert_eq!(p.font_px_override(), None);
        assert_eq!(p.effective_font_px(), 12.0);
        assert_ne!(base_px, 0.0);

        // 8. Pane Configure resize keeps focused overflowing composer caret visible.
        let long_draft = (1..=12)
            .map(|i| format!("draft line {i} with enough characters to wrap on narrow panes"))
            .collect::<Vec<_>>()
            .join("\n");
        p.handle_message(CompositorMessage::Input {
            surface: SurfaceId(42),
            event: SurfaceInput::Paste(long_draft),
        });
        let _ = p.poll(0.0);
        p.handle_message(CompositorMessage::Configure {
            surface: SurfaceId(42),
            configure: WindowConfigure {
                serial: ConfigureSerial(9),
                width: 320.0,
                height: 360.0,
                depth: 0.0,
                flags: WindowStateFlags {
                    focused: true,
                    ..WindowStateFlags::default()
                },
            },
        });
        assert!(p.composer_scroll_to_caret);
        let _ = p.poll(0.0);
        assert!(!p.composer_scroll_to_caret);
        assert!(p.composer.scroll_px() > 0.0);
    }

    #[test]
    fn fix_round_table_col2_hit_tools_present_toggle_misc_label_zoom_cap_and_retry_reset() {
        // 1. D1: Double-clicking column 2 ("12345") in a multi-column GFM grid table selects
        //    "12345", NOT column 1 ("alpha").
        let mut table_fold = TranscriptFold::new();
        table_fold.generation = 1;
        table_fold.entries = vec![FoldEntry {
            id: 1,
            timestamp: "12:00:00".to_owned(),
            at: 10,
            seq: 0,
            abandoned: false,
            kind: FoldEntryKind::AssistantText {
                text: "| Name | Value |\n|---|--:|\n| alpha | 12345 |".to_owned(),
            },
        }];
        let mut p_tbl = make_provider_with_fold(table_fold);
        p_tbl.size = (640.0, 420.0);
        let _ = p_tbl.poll(0.0);
        let painted_12345 = p_tbl.ui_draw_list().unwrap().clips[0]
            .texts
            .iter()
            .find(|t| t.text == "12345")
            .expect("painted '12345' in table")
            .pos;
        let click_x = painted_12345[0] + 10.0;
        let click_y = painted_12345[1] + 6.0;
        // Double-click at column 2 coordinates.
        click_at(&mut p_tbl, click_x, click_y);
        click_at(&mut p_tbl, click_x, click_y);
        assert_eq!(
            p_tbl.extract_timeline_selection().as_deref(),
            Some("12345"),
            "double-clicking column 2 must select '12345'"
        );

        // 2. D2 + D5: Transcript with only Edit, Command, and Other calls labels Other as "Misc"
        //    (distinct from master "Tools"), and clicking "Tools" once after toggling all present
        //    categories off immediately re-enables them on the FIRST click.
        let mut tool_fold = TranscriptFold::new();
        tool_fold.generation = 1;
        tool_fold.entries = vec![
            FoldEntry {
                id: 10,
                timestamp: "12:01:00".to_owned(),
                at: 10,
                seq: 0,
                abandoned: false,
                kind: FoldEntryKind::ToolGroup {
                    category: FoldToolCategory::Edit,
                    calls: vec![FoldToolCall {
                        call_id: "c1".into(),
                        name: "edit_file".into(),
                        action: "edit".into(),
                        category: FoldToolCategory::Edit,
                        target: "src/lib.rs".into(),
                        status: FoldToolStatus::Ok,
                        ..FoldToolCall::default()
                    }],
                },
            },
            FoldEntry {
                id: 11,
                timestamp: "12:01:01".to_owned(),
                at: 20,
                seq: 1,
                abandoned: false,
                kind: FoldEntryKind::ToolGroup {
                    category: FoldToolCategory::Command,
                    calls: vec![FoldToolCall {
                        call_id: "c2".into(),
                        name: "run_command".into(),
                        action: "bash".into(),
                        category: FoldToolCategory::Command,
                        target: "cargo test".into(),
                        status: FoldToolStatus::Ok,
                        ..FoldToolCall::default()
                    }],
                },
            },
            FoldEntry {
                id: 12,
                timestamp: "12:01:02".to_owned(),
                at: 30,
                seq: 2,
                abandoned: false,
                kind: FoldEntryKind::ToolGroup {
                    category: FoldToolCategory::Other,
                    calls: vec![FoldToolCall {
                        call_id: "c3".into(),
                        name: "custom_tool".into(),
                        action: "other".into(),
                        category: FoldToolCategory::Other,
                        target: "custom".into(),
                        status: FoldToolStatus::Ok,
                        ..FoldToolCall::default()
                    }],
                },
            },
        ];
        let mut p_tools = make_provider_with_fold(tool_fold);
        let _ = p_tools.poll(0.0);
        let chips_initial = p_tools
            .source
            .with_fold(|_, _, fold| build_filter_chips(&fold.entries, p_tools.filters));
        assert_eq!(
            chips_initial.iter().filter(|c| c.label == "Tools").count(),
            1,
            "only the master chip should be labelled 'Tools'"
        );
        assert!(
            chips_initial
                .iter()
                .any(|c| c.id == "other" && c.label == "Misc"),
            "Other category chip must be labelled 'Misc'"
        );

        // Click Edits, Commands, and Misc off individually.
        for chip_id in ["edit", "command", "other"] {
            let hb = p_tools
                .ui_draw_list()
                .unwrap()
                .hit_boxes
                .iter()
                .find(|h| h.id == format!("{CHAT_FILTER_HIT_PREFIX}{chip_id}"))
                .expect("tool category chip hit box")
                .rect;
            click_at(&mut p_tools, hb[0] + hb[2] * 0.5, hb[1] + hb[3] * 0.5);
            let _ = p_tools.poll(0.0);
        }
        assert!(
            p_tools.project_fold().blocks.is_empty(),
            "all present tool blocks should now be filtered out"
        );
        let chips_off = p_tools
            .source
            .with_fold(|_, _, fold| build_filter_chips(&fold.entries, p_tools.filters));
        let tools_chip_off = chips_off.iter().find(|c| c.id == "tools").unwrap();
        assert!(
            !tools_chip_off.active,
            "Tools master chip must show inactive when all present categories are off"
        );

        // ONE click on Tools must turn all present categories back ON immediately.
        let tools_hb = p_tools
            .ui_draw_list()
            .unwrap()
            .hit_boxes
            .iter()
            .find(|h| h.id == format!("{CHAT_FILTER_HIT_PREFIX}tools"))
            .expect("Tools master chip hit box")
            .rect;
        click_at(
            &mut p_tools,
            tools_hb[0] + tools_hb[2] * 0.5,
            tools_hb[1] + tools_hb[3] * 0.5,
        );
        let _ = p_tools.poll(0.0);
        assert_eq!(
            p_tools.project_fold().blocks.len(),
            3,
            "single click on inactive Tools chip must re-enable all present tool categories"
        );

        // 3. D6: Zooming in at an already-saturated 22px theme font cap returns false without
        //    pinning `font_px_override`.
        let max_theme = ThemeTokens {
            font_px: CHAT_MAX_FONT_PX,
            ..ThemeTokens::default()
        };
        p_tools.sync_theme(&max_theme);
        assert_eq!(p_tools.font_px_override(), None);
        assert!(!p_tools.set_font_px_override(Some(CHAT_MAX_FONT_PX + 2.0)));
        assert_eq!(
            p_tools.font_px_override(),
            None,
            "saturated zoom-in must not pin font_px_override"
        );

        // 4. #7: `retry_stream` resets fold generation and unread tracking cleanly.
        p_tools.last_fold_gen = 5;
        p_tools.last_first_block_id = Some(10);
        p_tools.last_tail_block_id = Some(12);
        p_tools.unread_below = 4;
        if let FoldSource::Test { state, .. } = &mut p_tools.source {
            *state = TranscriptFollowState::Error("closed".to_owned());
        }
        assert!(p_tools.retry_stream());
        assert_eq!(p_tools.last_fold_gen, u64::MAX);
        assert_eq!(p_tools.last_first_block_id, None);
        assert_eq!(p_tools.last_tail_block_id, None);
        assert_eq!(p_tools.unread_below, 0);
    }
}
