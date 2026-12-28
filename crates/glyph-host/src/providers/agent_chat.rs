//! Native `glyph-ui` Agent Chat / Transcript [`SurfaceProvider`] backed by `fleet-client`'s
//! zero-poll `stream.sock` transcript follower.
//!
//! Renders structured human/assistant Markdown conversation blocks, collapsible categorized tool
//! cards, filter chips, search bar, quiet `Waiting` terminal cue, and an inline reply composer
//! into a cached `Arc<UiDrawList>` drawn natively via `WindowContent::Ui`.

use std::borrow::Cow;
use std::collections::HashSet;
use std::path::PathBuf;
use std::sync::{Arc, OnceLock};
use std::time::Instant;

use fleet_client::{
    FoldEntry, FoldEntryKind, FoldToolCategory, FoldToolStatus, TranscriptFold,
    TranscriptFollowState, TranscriptFollower, TranscriptTarget, Wake,
};
use glyph_port::{
    CompositorMessage, ContentKind, Modifiers, MouseButton, SurfaceInput, SurfaceMessage,
    SurfaceMeta, SurfaceProvider,
};
use glyph_ui::{
    build_agent_chat_view, parse_chat_link_hit, AgentChatModel, ChatBlock, ChatBlockKind,
    ChatFilterChip, ChatToolCategory, ChatToolItem, ChatToolStatus, ScrollAnchor, ScrollState,
    ScrollbarGeom, ScrollbarMetrics, TextInputState, ThemeTokens, UiDrawList, CHAT_COMPOSER_HIT_ID,
    CHAT_FILTER_HIT_PREFIX, CHAT_JUMP_TERMINAL_HIT_ID, CHAT_LINK_HIT_PREFIX,
    CHAT_LOAD_OLDER_HIT_ID, CHAT_SCROLLBAR_HIT_ID, CHAT_SEARCH_CLEAR_HIT_ID, CHAT_SEARCH_HIT_ID,
    CHAT_SEND_HIT_ID, CHAT_TOGGLE_BLOCK_HIT_PREFIX, CHAT_TOGGLE_CALL_HIT_PREFIX,
};
use glyph_wm::{ConfigureSerial, SurfaceId};

/// Quiet status banner shown when the bound agent is waiting on an interactive harness prompt.
pub const WAITING_PROMPT_HINT: &str = "Waiting on prompt — press Mod+Z to answer in terminal";

const DEFAULT_CHAT_SIZE: (f32, f32) = (800.0, 600.0);
const DEFAULT_STATUS_COLOR: [f32; 4] = [0.46, 0.64, 0.88, 1.0];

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
}

/// Active header chip filter controlling which transcript blocks appear in the chat timeline.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
enum ChatFilter {
    #[default]
    All,
    Talk,
    Category(ChatToolCategory),
}

impl ChatFilter {
    fn parse(raw: &str) -> Option<Self> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "all" => Some(Self::All),
            "talk" => Some(Self::Talk),
            "read" => Some(Self::Category(ChatToolCategory::Read)),
            "edit" => Some(Self::Category(ChatToolCategory::Edit)),
            "write" => Some(Self::Category(ChatToolCategory::Write)),
            "command" => Some(Self::Category(ChatToolCategory::Command)),
            "search" => Some(Self::Category(ChatToolCategory::Search)),
            "agent" => Some(Self::Category(ChatToolCategory::Agent)),
            "web" => Some(Self::Category(ChatToolCategory::Web)),
            "other" => Some(Self::Category(ChatToolCategory::Other)),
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

/// Layout geometry retained from the last [`build_agent_chat_view`] pass without duplicating the
/// rendered [`UiDrawList`].
#[derive(Clone, Copy, Debug, Default)]
struct ChatLayoutGeom {
    content_height: f32,
    viewport_height: f32,
    list_rect: [f32; 4],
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
        ChatBlockKind::User { text, origin } => {
            contains_case_insensitive(text, query_lower)
                || origin
                    .as_deref()
                    .is_some_and(|o| contains_case_insensitive(o, query_lower))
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

fn entry_matches_filter(entry: &FoldEntry, filter: ChatFilter) -> bool {
    match filter {
        ChatFilter::All => true,
        ChatFilter::Talk => matches!(
            entry.kind,
            FoldEntryKind::UserPrompt { .. }
                | FoldEntryKind::AssistantText { .. }
                | FoldEntryKind::Notice { .. }
        ),
        ChatFilter::Category(cat) => match &entry.kind {
            FoldEntryKind::ToolGroup { category, calls } => {
                map_tool_category(*category) == cat
                    || calls.iter().any(|c| map_tool_category(c.category) == cat)
            }
            _ => false,
        },
    }
}

fn build_filter_chips(entries: &[FoldEntry], active: ChatFilter) -> Vec<ChatFilterChip> {
    let mut talk_count = 0usize;
    let mut cat_counts = [0usize; ChatToolCategory::ALL.len()];

    for entry in entries {
        match &entry.kind {
            FoldEntryKind::UserPrompt { .. }
            | FoldEntryKind::AssistantText { .. }
            | FoldEntryKind::Notice { .. } => {
                talk_count += 1;
            }
            FoldEntryKind::ToolGroup { category, calls } => {
                if calls.is_empty() {
                    let mapped = map_tool_category(*category);
                    if let Some(idx) = ChatToolCategory::ALL.iter().position(|&c| c == mapped) {
                        cat_counts[idx] += 1;
                    }
                } else {
                    for call in calls {
                        let mapped = map_tool_category(call.category);
                        if let Some(idx) = ChatToolCategory::ALL.iter().position(|&c| c == mapped) {
                            cat_counts[idx] += 1;
                        }
                    }
                }
            }
            FoldEntryKind::Thinking { .. } => {}
        }
    }

    let mut chips = Vec::with_capacity(2 + ChatToolCategory::ALL.len());
    chips.push(ChatFilterChip {
        id: "all".to_owned(),
        label: "All".to_owned(),
        count: entries.len(),
        active: active == ChatFilter::All,
    });
    chips.push(ChatFilterChip {
        id: "talk".to_owned(),
        label: "Talk".to_owned(),
        count: talk_count,
        active: active == ChatFilter::Talk,
    });
    for (cat, &count) in ChatToolCategory::ALL.iter().zip(&cat_counts) {
        let is_active = active == ChatFilter::Category(*cat);
        if count > 0 || is_active {
            chips.push(ChatFilterChip {
                id: ChatFilter::category_id(*cat).to_owned(),
                label: cat.label().to_owned(),
                count,
                active: is_active,
            });
        }
    }
    chips
}

/// Live scrollable Agent Chat surface provider rendering into a native `Arc<UiDrawList>`.
pub struct AgentChatProvider {
    surface_id: SurfaceId,
    binding: AgentChatBinding,
    meta: SurfaceMeta,
    source: FoldSource,
    last_fold_gen: u64,
    last_follow_state: TranscriptFollowState,
    last_loading_older: bool,
    last_first_block_id: Option<u64>,
    size: (f32, f32),
    focused: bool,
    visible: bool,
    theme: ThemeTokens,
    font_px: f32,
    scroll: ScrollState,
    active_filter: ChatFilter,
    expanded_blocks: HashSet<u64>,
    expanded_calls: HashSet<(u64, usize)>,
    search_open: bool,
    search_input: TextInputState,
    search_focused: bool,
    composer: TextInputState,
    composer_focused: bool,
    composer_error: Option<String>,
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
    /// Construct a live [`AgentChatProvider`] subscribed to `stream_sock` (when `Some`) or
    /// offline/disconnected (when `None`, e.g. in unit tests or when `GLYPH_NO_FLEET=1`).
    #[must_use]
    pub fn new(
        surface_id: SurfaceId,
        binding: AgentChatBinding,
        stream_sock: Option<PathBuf>,
        control_sock: Option<PathBuf>,
        wake: Wake,
    ) -> Self {
        let source = match stream_sock {
            Some(sock) => FoldSource::Live(TranscriptFollower::start(
                sock,
                control_sock,
                binding.transcript_target(),
                wake,
            )),
            None => FoldSource::Offline,
        };
        Self::with_source(surface_id, binding, source)
    }

    fn with_source(surface_id: SurfaceId, binding: AgentChatBinding, source: FoldSource) -> Self {
        let title = match &binding.host {
            Some(h) if !h.is_empty() => format!("{}@{}: chat", binding.agent_name, h),
            _ => format!("{}: chat", binding.agent_name),
        };
        let meta = SurfaceMeta {
            title,
            app_id: "chat".to_owned(),
            kind: ContentKind::UiTree,
            ..SurfaceMeta::default()
        };
        let theme = ThemeTokens::default();
        let font_px = theme.font_px;
        let harness = binding.harness.clone();
        Self {
            surface_id,
            binding,
            meta,
            source,
            last_fold_gen: 0,
            last_follow_state: TranscriptFollowState::Connecting,
            last_loading_older: false,
            last_first_block_id: None,
            size: DEFAULT_CHAT_SIZE,
            focused: false,
            visible: true,
            theme,
            font_px,
            scroll: ScrollState::new_anchored(ScrollAnchor::Bottom),
            active_filter: ChatFilter::All,
            expanded_blocks: HashSet::new(),
            expanded_calls: HashSet::new(),
            search_open: false,
            search_input: TextInputState::new(),
            search_focused: false,
            composer: TextInputState::new(),
            composer_focused: false,
            composer_error: None,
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
        if self.composer.as_str().is_empty() && !draft.trim().is_empty() {
            let _ = self.composer.insert_str(draft);
        }
        self.composer_error = Some(error);
        self.dirty = true;
    }

    /// Sync current Stage [`ThemeTokens`] and rebuild the cached [`UiDrawList`] when dirty.
    pub fn sync_theme(&mut self, theme: &ThemeTokens) {
        if self.theme != *theme {
            self.theme = theme.clone();
            self.font_px = theme.font_px;
            self.dirty = true;
        }
        let _ = self.rebuild_if_dirty();
    }

    /// Latest rendered native UI draw list for `WindowContent::Ui`.
    #[must_use]
    pub fn ui_draw_list(&self) -> Option<Arc<UiDrawList>> {
        self.cached_draw.as_ref().map(Arc::clone)
    }

    /// Drain pending host-side actions (`SendMessage`, `JumpToTerminal`, `OpenLink`).
    pub fn take_host_commands(&mut self) -> Vec<AgentChatCommand> {
        std::mem::take(&mut self.pending_commands)
    }

    /// Whether the cached UI draw list has unsynced mutations awaiting a rebuild/redraw.
    #[must_use]
    pub const fn is_dirty(&self) -> bool {
        self.dirty
    }

    /// Whether smooth scrolling is currently settling and needs another display frame.
    #[must_use]
    pub fn is_animating(&self) -> bool {
        self.scroll.is_animating()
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
            let filters = build_filter_chips(&fold.entries, self.active_filter);
            let mut blocks = Vec::with_capacity(fold.entries.len());
            for entry in &fold.entries {
                if !entry_matches_filter(entry, self.active_filter) {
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
            }
        })
    }

    fn fold_entry_to_block(&self, entry: &FoldEntry) -> ChatBlock {
        let kind = match &entry.kind {
            FoldEntryKind::UserPrompt { text, origin } => ChatBlockKind::User {
                text: text.clone(),
                origin: origin.clone(),
            },
            FoldEntryKind::AssistantText { text } => {
                ChatBlockKind::Assistant { text: text.clone() }
            }
            FoldEntryKind::Thinking { text } => ChatBlockKind::Thinking {
                text: text.clone(),
                expanded: self.expanded_blocks.contains(&entry.id),
            },
            FoldEntryKind::ToolGroup { category, calls } => ChatBlockKind::ToolGroup {
                category: map_tool_category(*category),
                expanded: self.expanded_blocks.contains(&entry.id),
                calls: calls
                    .iter()
                    .enumerate()
                    .map(|(idx, call)| ChatToolItem {
                        call_id: call.call_id.clone(),
                        name: call.name.clone(),
                        category: map_tool_category(call.category),
                        target: call.target.clone(),
                        detail: call.detail.clone(),
                        status: map_tool_status(call.status),
                        output: call.output.clone(),
                        expanded: self.expanded_calls.contains(&(entry.id, idx)),
                    })
                    .collect(),
            },
            FoldEntryKind::Notice { text, .. } => ChatBlockKind::Notice { text: text.clone() },
        };
        ChatBlock {
            id: entry.id,
            timestamp: entry.timestamp.clone(),
            abandoned: entry.abandoned,
            kind,
        }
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

        let projected = self.project_fold();
        self.last_fold_gen = projected.fold_gen;
        self.last_follow_state = projected.follow_state;
        self.last_loading_older = projected.loading_older;

        let w = self.size.0.max(1.0);
        let h = self.size.1.max(1.0);
        let prev_content_h = self.scroll.content_height();
        let painted_view_top = self.scroll.view_top_px();
        let waiting_hint = self.waiting.then_some(WAITING_PROMPT_HINT);
        let host = self.binding.host.as_deref().unwrap_or("");
        let harness = if !self.harness.is_empty() {
            self.harness.as_str()
        } else if !projected.fold_harness.is_empty() {
            projected.fold_harness.as_str()
        } else {
            self.binding.harness.as_str()
        };
        let placeholder = if self.binding.agent_name.is_empty() {
            Cow::Borrowed("Send a message…")
        } else {
            Cow::Owned(format!("Message {}…", self.binding.agent_name))
        };

        let mut model = AgentChatModel {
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
            composer_focused: self.composer_focused,
            composer_placeholder: placeholder.as_ref(),
            composer_error: self.composer_error.as_deref(),
            has_older_history: projected.has_older_history,
            loading_older: projected.loading_older,
            scroll_offset_px: painted_view_top,
            hovered_hit: self.hovered_hit.as_deref(),
            font_px: self.font_px,
        };

        let mut out = build_agent_chat_view(&model, w, h, &self.theme);
        #[cfg(test)]
        let effective_content_h = out.content_height.max(self.test_min_content_height);
        #[cfg(not(test))]
        let effective_content_h = out.content_height;

        self.scroll
            .set_bounds(effective_content_h, out.viewport_height);
        if prev_content_h > 0.0
            && effective_content_h > prev_content_h
            && projected.first_block_id.is_some()
            && projected.first_block_id == self.last_first_block_id
        {
            self.scroll
                .adjust_on_content_append(effective_content_h - prev_content_h);
        }
        self.last_first_block_id = projected.first_block_id;

        let adjusted_view_top = self.scroll.view_top_px();
        if (adjusted_view_top - painted_view_top).abs() > 0.5 {
            model.scroll_offset_px = adjusted_view_top;
            out = build_agent_chat_view(&model, w, h, &self.theme);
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
        };
        self.cached_draw = Some(Arc::new(out.draw_list));
        self.dirty = false;
        self.content_gen = self.content_gen.wrapping_add(1);
        true
    }

    fn scrub_scrollbar(&mut self, y: f32) {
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

    fn handle_left_click(&mut self, x: f32, y: f32) {
        let hit = self
            .cached_draw
            .as_deref()
            .and_then(|dl| dl.hit_test(x, y))
            .map(str::to_owned);
        match hit.as_deref() {
            Some(id) if id.starts_with(CHAT_FILTER_HIT_PREFIX) => {
                let suffix = &id[CHAT_FILTER_HIT_PREFIX.len()..];
                if let Some(filter) = ChatFilter::parse(suffix) {
                    if self.active_filter != filter {
                        self.active_filter = filter;
                        self.scroll.scroll_to_bottom();
                        self.dirty = true;
                    }
                }
            }
            Some(id) if id.starts_with(CHAT_TOGGLE_BLOCK_HIT_PREFIX) => {
                if let Ok(bid) = id[CHAT_TOGGLE_BLOCK_HIT_PREFIX.len()..].parse::<u64>() {
                    if !self.expanded_blocks.remove(&bid) {
                        self.expanded_blocks.insert(bid);
                    }
                    self.dirty = true;
                }
            }
            Some(id) if id.starts_with(CHAT_TOGGLE_CALL_HIT_PREFIX) => {
                let rest = &id[CHAT_TOGGLE_CALL_HIT_PREFIX.len()..];
                if let Some((bid_s, idx_s)) = rest.split_once(':') {
                    if let (Ok(bid), Ok(idx)) = (bid_s.parse::<u64>(), idx_s.parse::<usize>()) {
                        let key = (bid, idx);
                        if !self.expanded_calls.remove(&key) {
                            self.expanded_calls.insert(key);
                        }
                        self.dirty = true;
                    }
                }
            }
            Some(CHAT_LOAD_OLDER_HIT_ID) => {
                self.source.request_older_page();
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
                self.dirty = true;
            }
            Some(CHAT_COMPOSER_HIT_ID) => {
                self.composer_focused = true;
                self.search_focused = false;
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
                if self.composer_focused || self.search_focused {
                    self.composer_focused = false;
                    self.search_focused = false;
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

    fn scroll_to_edge(&mut self, top: bool) -> bool {
        let before = self.scroll.offset_px();
        if top {
            self.scroll.scroll_to_top();
        } else {
            self.scroll.scroll_to_bottom();
        }
        (self.scroll.offset_px() - before).abs() > 1e-4
    }

    fn handle_key(&mut self, key: &str, text: Option<&str>, mods: Modifiers) {
        if self.search_focused {
            match key {
                "Escape" => {
                    self.search_open = false;
                    self.search_input.clear();
                    self.search_focused = false;
                    self.dirty = true;
                }
                "Enter" | "Return" => {
                    self.search_focused = false;
                    self.dirty = true;
                }
                _ => {
                    if Self::edit_text_input(&mut self.search_input, key, text, mods) {
                        self.dirty = true;
                    }
                }
            }
            return;
        }

        if self.composer_focused {
            match key {
                "Escape" => {
                    self.composer_focused = false;
                    self.dirty = true;
                }
                "Enter" | "Return" if !mods.ctrl && !mods.alt && !mods.super_key => {
                    if !mods.shift {
                        self.submit_composer();
                    }
                }
                _ => {
                    if Self::edit_text_input(&mut self.composer, key, text, mods) {
                        self.composer_error = None;
                        self.dirty = true;
                    }
                }
            }
            return;
        }

        // Unfocused navigation shortcuts.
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
            "Escape" if self.search_open => {
                self.search_open = false;
                self.search_input.clear();
                self.dirty = true;
            }
            "i" | "Enter" | "Return" => {
                self.composer_focused = true;
                self.search_focused = false;
                self.dirty = true;
            }
            "PageUp" => {
                if self.scroll.on_line_delta(page_lines, now) {
                    self.dirty = true;
                }
            }
            "PageDown" => {
                if self.scroll.on_line_delta(-page_lines, now) {
                    self.dirty = true;
                }
            }
            "k" | "ArrowUp" | "Up" => {
                if self.scroll.on_line_delta(1.0, now) {
                    self.dirty = true;
                }
            }
            "j" | "ArrowDown" | "Down" => {
                if self.scroll.on_line_delta(-1.0, now) {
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
                if self.hovered_hit.take().is_some() {
                    self.dirty = true;
                }
            }
            SurfaceInput::PointerMotion { x, y, .. } => {
                if self.scrollbar_dragging {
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
                ..
            } => {
                if pressed {
                    self.handle_left_click(x, y);
                } else {
                    self.scrollbar_dragging = false;
                }
            }
            SurfaceInput::PointerButton { .. } => {}
            SurfaceInput::Scroll { dy, .. } => {
                // `SurfaceInput::Scroll.dy` matches winit `LineDelta` (+dy = wheel UP toward
                // older history, -dy = wheel DOWN toward bottom). Because `self.scroll` uses
                // `ScrollAnchor::Bottom` (`offset_px == 0` at bottom, increasing upward), `+dy`
                // scrolls UP into history and `-dy` scrolls DOWN to the live bottom.
                if self.scroll.on_line_delta(dy, Instant::now()) {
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
            SurfaceInput::Paste(text) => {
                if self.search_focused {
                    if self.search_input.insert_str(&text) {
                        self.dirty = true;
                    }
                } else {
                    let focus_changed = !self.composer_focused;
                    self.composer_focused = true;
                    let inserted = self.composer.insert_str(&text);
                    if inserted {
                        self.composer_error = None;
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
                self.size = (configure.width.max(1.0), configure.height.max(1.0));
                self.focused = configure.flags.focused;
                self.pending_ack = Some(configure.serial);
                self.dirty = true;
            }
            CompositorMessage::Focus { focused, .. } => {
                if self.focused != focused {
                    self.focused = focused;
                    if !focused {
                        self.scrollbar_dragging = false;
                    }
                    self.dirty = true;
                }
            }
            CompositorMessage::Visibility { visible, .. } => {
                if self.visible != visible {
                    self.visible = visible;
                    if !visible {
                        self.scrollbar_dragging = false;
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
            self.dirty = true;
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
                fold: Box::new(fold),
            },
        )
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

        // Filter chips: All (6), Talk (3), Edits (2 calls), Commands (1 call) — zero categories omitted.
        let summary: Vec<(&str, usize, bool)> = proj
            .filters
            .iter()
            .map(|c| (c.id.as_str(), c.count, c.active))
            .collect();
        assert_eq!(
            summary,
            vec![
                ("all", 6, true),
                ("talk", 3, false),
                ("edit", 2, false),
                ("command", 1, false),
            ]
        );

        // Click filter chip "talk" -> only User, Assistant, Notice blocks remain and scroll resets to bottom.
        p.test_min_content_height = 2000.0;
        p.test_hit_boxes = vec![
            UiHitBox {
                id: format!("{CHAT_FILTER_HIT_PREFIX}talk"),
                rect: [10.0, 10.0, 60.0, 24.0],
            },
            UiHitBox {
                id: format!("{CHAT_FILTER_HIT_PREFIX}edit"),
                rect: [80.0, 10.0, 60.0, 24.0],
            },
        ];
        let _ = p.poll(0.0);
        p.scroll.scroll_to_top();
        assert!(!p.scroll.is_at_bottom());

        click_at(&mut p, 20.0, 20.0);
        assert!(
            p.scroll.is_at_bottom(),
            "filter switch must reset scroll to bottom"
        );
        let talk_proj = p.project_fold();
        assert_eq!(talk_proj.blocks.len(), 3);
        assert!(talk_proj.blocks.iter().all(|b| matches!(
            b.kind,
            ChatBlockKind::User { .. }
                | ChatBlockKind::Assistant { .. }
                | ChatBlockKind::Notice { .. }
        )));

        // Click filter chip "edit" -> only Edit ToolGroup remains.
        click_at(&mut p, 95.0, 20.0);
        let edit_proj = p.project_fold();
        assert_eq!(edit_proj.blocks.len(), 1);
        assert_eq!(edit_proj.blocks[0].id, 3);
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
    fn composer_enter_sends_command_and_waiting_hint_jumps_to_terminal() {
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

        // Focus composer via click, type + paste, Shift+Enter does NOT send, Enter sends.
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

        send_key(&mut p, "Enter", None, Modifiers::default());
        assert_eq!(
            p.take_host_commands(),
            vec![AgentChatCommand::SendMessage {
                agent: "builder".to_owned(),
                host: Some("peer-1".to_owned()),
                text: "hi there".to_owned(),
            }]
        );
        assert!(p.composer.is_empty());

        // Paste while unfocused focuses composer and inserts; clicking Send submits it.
        send_key(&mut p, "Escape", None, Modifiers::default());
        assert!(!p.composer_focused);
        p.handle_message(CompositorMessage::Input {
            surface: SurfaceId(42),
            event: SurfaceInput::Paste("via button".to_owned()),
        });
        assert!(p.composer_focused);
        click_at(&mut p, 640.0, 560.0);
        assert_eq!(
            p.take_host_commands(),
            vec![AgentChatCommand::SendMessage {
                agent: "builder".to_owned(),
                host: Some("peer-1".to_owned()),
                text: "via button".to_owned(),
            }]
        );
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
}
