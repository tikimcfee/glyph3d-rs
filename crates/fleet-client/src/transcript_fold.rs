//! Stream-safe lossless fold model for `rmuxai` live transcripts (`stream.sock` + `OP_TRANSCRIPT`).
//!
//! Consumes [`agent_wire::TranscriptStreamFrame`] and paged `OP_TRANSCRIPT` event maps,
//! grouping consecutive tool invocations into collapsible category cards while preserving
//! user prompts, assistant Markdown replies, thinking blocks, `omitted` / `abandoned` updates,
//! and backward-page history prepends without clobbering held tool results.

use std::collections::{BTreeMap, BTreeSet};

use agent_wire::TranscriptStreamFrame;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

/// Canonical high-level tool category mapped from `rmuxai` `ToolEvent.action` strings.
#[derive(
    Clone, Copy, Debug, Default, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize,
)]
#[serde(rename_all = "snake_case")]
pub enum FoldToolCategory {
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

impl FoldToolCategory {
    /// All canonical categories in stable display order.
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

    /// Classify a wire `action` string (`read|edit|write|bash|grep|glob|task|ask|fetch|search|skill|send|noise`).
    #[must_use]
    pub fn from_wire_action(action: &str) -> Self {
        match action.trim().to_ascii_lowercase().as_str() {
            "read" => Self::Read,
            "edit" => Self::Edit,
            "write" => Self::Write,
            "bash" | "shell" | "run" | "command" => Self::Command,
            "grep" | "glob" | "search" => Self::Search,
            "task" | "agent" | "send" | "ask" | "skill" => Self::Agent,
            "fetch" | "web" => Self::Web,
            _ => Self::Other,
        }
    }

    /// Fallback classification from a raw tool `name` when `action` is absent or empty.
    #[must_use]
    pub fn from_tool_name(name: &str) -> Self {
        let lower = name.trim().to_ascii_lowercase();
        if lower.is_empty() {
            return Self::Other;
        }
        let direct = Self::from_wire_action(&lower);
        if direct != Self::Other {
            return direct;
        }
        match lower.as_str() {
            "read_file" | "view_file" | "view_file_outline" | "view_code_item" | "notebookread" => {
                Self::Read
            }
            "edit_file"
            | "multiedit"
            | "notebookedit"
            | "replace_file_content"
            | "multi_replace_file_content" => Self::Edit,
            "write_file" | "write_to_file" => Self::Write,
            "run_command" | "command_status" | "send_command_input" | "shell_exec" => Self::Command,
            "grep_search" | "find_by_name" | "list_dir" | "find_files" | "codebase_search" => {
                Self::Search
            }
            "invoke_subagent" | "send_message" | "define_subagent" | "manage_subagents"
            | "agentswarm" | "workflow" | "askuserquestion" | "ask_question" => Self::Agent,
            "webfetch" | "fetchurl" | "websearch" | "search_web" | "read_url_content" => Self::Web,
            _ => {
                if lower.contains("web") || lower.contains("fetch") || lower.contains("url") {
                    Self::Web
                } else if lower.contains("read") || lower.contains("view_file") {
                    Self::Read
                } else if lower.contains("edit") || lower.contains("replace") {
                    Self::Edit
                } else if lower.contains("write") {
                    Self::Write
                } else if lower.contains("bash")
                    || lower.contains("shell")
                    || lower.contains("command")
                {
                    Self::Command
                } else if lower.contains("grep")
                    || lower.contains("glob")
                    || lower.contains("search")
                    || lower.contains("find")
                {
                    Self::Search
                } else if lower.contains("agent") || lower.contains("subagent") {
                    Self::Agent
                } else {
                    Self::Other
                }
            }
        }
    }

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

/// Lifecycle state of one tool invocation inside a folded tool group.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FoldToolStatus {
    #[default]
    Running,
    Ok,
    Error,
    Abandoned,
}

/// One folded tool call preserving wire target, detail, status, output, and subagent links.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct FoldToolCall {
    pub call_id: String,
    pub name: String,
    pub action: String,
    pub category: FoldToolCategory,
    pub target: String,
    pub detail: String,
    pub status: FoldToolStatus,
    pub output: Option<String>,
    pub file_diff: Option<String>,
    pub sub_sessions: Vec<String>,
    pub omitted: bool,
}

/// Structured content of one display block in [`TranscriptFold`].
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum FoldEntryKind {
    UserPrompt {
        text: String,
        origin: Option<String>,
    },
    AssistantText {
        text: String,
    },
    Thinking {
        text: String,
    },
    ToolGroup {
        category: FoldToolCategory,
        calls: Vec<FoldToolCall>,
    },
    Notice {
        text: String,
        omitted: bool,
    },
}

/// One stable display block inside [`TranscriptFold`].
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct FoldEntry {
    /// Stable monotonic block ID within this fold instance (used for expand/collapse state).
    pub id: u64,
    /// Display timestamp (`HH:MM:SS` or short ISO time) extracted from the wire event.
    pub timestamp: String,
    /// Source byte offset (`e.at`) for deduplication and resume ordering (`-1` if absent).
    pub at: i64,
    /// Per-line event sequence (`e.seq`) for deduplication (`-1` if absent).
    pub seq: i64,
    /// True when the wire event (or a subsequent slim `op: "update"`) marked this entry as part of
    /// an abandoned/retried conversation branch.
    #[serde(default)]
    pub abandoned: bool,
    pub kind: FoldEntryKind,
}

/// Lossless incremental transcript fold fed by `stream.sock` frames and `OP_TRANSCRIPT` pages.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct TranscriptFold {
    pub session_id: String,
    pub harness: String,
    pub session_token: String,
    pub entries: Vec<FoldEntry>,
    /// Earliest byte offset (`at`) currently folded, used for backward paging (`until: first_at`).
    pub first_at: Option<i64>,
    /// Latest byte offset (`at`) seen on the live stream, used for gapless reconnect (`from`).
    pub last_at: i64,
    /// Latest per-line `seq` at `last_at`, used for gapless reconnect (`from_seq`).
    pub last_seq: i64,
    pub has_more_history: bool,
    pub ended: bool,
    /// Optional terminal end reason reported by `TranscriptStreamFrame::End`.
    pub end_reason: Option<String>,
    pub last_error: Option<String>,
    pub generation: u64,
    next_entry_id: u64,
    /// Maps stable non-tool wire `id` -> index in `self.entries`.
    entry_by_wire_id: BTreeMap<String, usize>,
    /// Reverse lookup (`FoldEntry.id` -> wire `id`) for rebuilding indices after prepend/drop.
    wire_id_by_entry_id: BTreeMap<u64, String>,
    /// Maps tool `call_id` -> `(entry_idx, call_idx)` inside `self.entries`.
    tool_by_call_id: BTreeMap<String, (usize, usize)>,
    /// `FoldEntry.id`s of still-provisional Claude Stop-hook replies (`say.provisional == true`).
    provisional_entry_ids: BTreeSet<u64>,
}

impl TranscriptFold {
    /// Construct an empty transcript fold (`last_at = -1`, `last_seq = -1`).
    #[must_use]
    pub fn new() -> Self {
        Self {
            last_at: -1,
            last_seq: -1,
            next_entry_id: 1,
            ..Self::default()
        }
    }

    /// Clear all folded entries when switching to a new session or token.
    pub fn reset_for_session(
        &mut self,
        session_id: impl Into<String>,
        harness: impl Into<String>,
        session_token: impl Into<String>,
    ) {
        self.session_id = session_id.into();
        self.harness = harness.into();
        self.session_token = session_token.into();
        self.entries.clear();
        self.first_at = None;
        self.last_at = -1;
        self.last_seq = -1;
        self.has_more_history = false;
        self.ended = false;
        self.end_reason = None;
        self.last_error = None;
        self.entry_by_wire_id.clear();
        self.wire_id_by_entry_id.clear();
        self.tool_by_call_id.clear();
        self.provisional_entry_ids.clear();
        self.bump_generation();
    }

    /// Drop unconfirmed provisional replies (`say.provisional == true`) before replaying after a
    /// reconnect, as required by `rmuxai/docs/EVENTS.md`.
    pub(crate) fn drop_provisional_entries(&mut self) -> bool {
        if self.provisional_entry_ids.is_empty() {
            return false;
        }
        let drop_ids = std::mem::take(&mut self.provisional_entry_ids);
        let before = self.entries.len();
        self.entries.retain(|e| !drop_ids.contains(&e.id));
        self.wire_id_by_entry_id
            .retain(|id, _| !drop_ids.contains(id));
        if self.entries.len() == before {
            return false;
        }
        self.rebuild_indices();
        self.bump_generation();
        true
    }

    /// Apply one [`agent_wire::TranscriptStreamFrame`] from `stream.sock`, returning `true` when
    /// visible fold state changed.
    pub fn apply_frame(&mut self, frame: &TranscriptStreamFrame) -> bool {
        match frame {
            TranscriptStreamFrame::Session(s) => {
                let incoming_tok = s.session_token.as_str();
                let incoming_sid = s.session.session_id.as_str();
                let token_switched = !self.session_token.is_empty()
                    && !incoming_tok.is_empty()
                    && token_generation(&self.session_token) != token_generation(incoming_tok);
                let session_id_switched = !self.session_id.is_empty()
                    && !incoming_sid.is_empty()
                    && self.session_id != incoming_sid;

                let mut changed = false;
                if token_switched || session_id_switched {
                    self.reset_for_session(
                        s.session.session_id.clone(),
                        s.session.harness.clone(),
                        s.session_token.clone(),
                    );
                    changed = true;
                } else {
                    if !incoming_sid.is_empty() && self.session_id != incoming_sid {
                        self.session_id = s.session.session_id.clone();
                        changed = true;
                    }
                    if !s.session.harness.is_empty() && self.harness != s.session.harness {
                        self.harness = s.session.harness.clone();
                        changed = true;
                    }
                    if !incoming_tok.is_empty() && self.session_token != incoming_tok {
                        self.session_token = s.session_token.clone();
                        changed = true;
                    }
                    if self.last_error.take().is_some() {
                        changed = true;
                    }
                }

                if s.first_at >= 0 {
                    let has_more = s.has_earlier || s.first_at > 0;
                    match self.first_at {
                        None => {
                            self.first_at = Some(s.first_at);
                            self.has_more_history = has_more;
                            changed = true;
                        }
                        Some(cur) if s.first_at < cur => {
                            self.first_at = Some(s.first_at);
                            self.has_more_history = has_more;
                            changed = true;
                        }
                        Some(cur) if s.first_at == cur && self.has_more_history != has_more => {
                            self.has_more_history = has_more;
                            changed = true;
                        }
                        Some(_) => {}
                    }
                } else if s.has_earlier && self.first_at != Some(0) && !self.has_more_history {
                    self.has_more_history = true;
                    changed = true;
                }

                if changed && !(token_switched || session_id_switched) {
                    self.bump_generation();
                }
                changed
            }
            TranscriptStreamFrame::Event(map) => self.apply_event_map(map),
            TranscriptStreamFrame::SessionChanged(sc) => {
                self.reset_for_session(
                    sc.session.session_id.clone(),
                    sc.session.harness.clone(),
                    sc.session_token.clone(),
                );
                true
            }
            TranscriptStreamFrame::End(end) => {
                self.ended = true;
                let reason = end.reason.trim();
                self.end_reason = (!reason.is_empty()).then(|| reason.to_owned());
                self.bump_generation();
                true
            }
            TranscriptStreamFrame::Error(err) => {
                let code = err.code.trim();
                let msg = err.message.trim();
                let formatted = match (code.is_empty(), msg.is_empty()) {
                    (false, false) => format!("{code}: {msg}"),
                    (true, false) => msg.to_owned(),
                    (false, true) => code.to_owned(),
                    (true, true) => "transcript stream error".to_owned(),
                };
                self.last_error = Some(formatted);
                self.bump_generation();
                true
            }
        }
    }

    /// Apply a single wire event map in forward order, returning `true` when fold state changed.
    pub fn apply_event_map(&mut self, event: &Map<String, Value>) -> bool {
        let kind = str_field(event, "kind").to_ascii_lowercase();
        if kind == "request" {
            // Model request blobs have a separate seq space and are not part of chat entries.
            return false;
        }

        let at_opt = event.get("at").and_then(Value::as_i64);
        let seq_opt = event.get("seq").and_then(Value::as_i64);
        let at = at_opt.unwrap_or(-1);
        let seq = seq_opt.unwrap_or(-1);
        let is_provisional = is_provisional_event(event);

        // Strict monotonic `(at, seq)` deduplication across reconnects.
        if at >= 0 && self.last_at >= 0 {
            if at < self.last_at {
                return false;
            }
            if at == self.last_at {
                if seq >= 0 && self.last_seq >= 0 && seq <= self.last_seq {
                    return false;
                }
                if seq < 0 && self.last_seq >= 0 {
                    return false;
                }
            }
        }

        // Advance cursor for non-provisional events even if the payload is empty/ignored.
        if !is_provisional && at >= 0 {
            if at > self.last_at {
                self.last_at = at;
                self.last_seq = seq;
            } else if at == self.last_at && seq > self.last_seq {
                self.last_seq = seq;
            }
            self.first_at = Some(self.first_at.map_or(at, |cur| cur.min(at)));
        }

        let op = str_field(event, "op").to_ascii_lowercase();
        let is_update = op == "update";
        let wire_id = str_field(event, "id").to_owned();
        let abandoned = event
            .get("abandoned")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        let omitted = event
            .get("omitted")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        let timestamp = format_event_timestamp(str_field(event, "ts"));

        // 1. Check in-place update for an already-tracked tool call (including slim abandoned or
        //    omitted updates whose `tool` object was stripped).
        let resolved_call_id = if kind == "tool" {
            resolve_tool_call_id(event, event.get("tool").and_then(Value::as_object))
        } else if !wire_id.is_empty() && self.tool_by_call_id.contains_key(&wire_id) {
            wire_id.clone()
        } else {
            String::new()
        };

        if !resolved_call_id.is_empty() {
            if let Some(&(entry_idx, call_idx)) = self.tool_by_call_id.get(&resolved_call_id) {
                let changed = self.apply_tool_update_in_place(
                    entry_idx,
                    call_idx,
                    event.get("tool").and_then(Value::as_object),
                    abandoned,
                    omitted,
                );
                if changed {
                    self.bump_generation();
                }
                return changed;
            }
        }

        // 2. Check in-place update for an already-tracked non-tool entry (e.g. confirmed
        //    provisional reply, slim abandon update, or omitted update marker).
        if !wire_id.is_empty() {
            if let Some(&entry_idx) = self.entry_by_wire_id.get(&wire_id) {
                let changed = self.apply_non_tool_update_in_place(
                    entry_idx,
                    &kind,
                    event,
                    at,
                    seq,
                    &timestamp,
                    abandoned,
                    omitted,
                    is_provisional,
                );
                if changed {
                    self.bump_generation();
                }
                return changed;
            }
        }

        // 3. Omitted markers (not matching an existing entry) become explicit omitted Notices.
        if kind == "omitted" || omitted {
            // An omitted update for an unknown earlier event should still leave a notice if not
            // already folded, unless it's an empty no-op.
            let text = format_omitted_notice(event);
            self.push_entry(
                wire_id,
                timestamp,
                at,
                seq,
                abandoned,
                FoldEntryKind::Notice {
                    text,
                    omitted: true,
                },
                false,
            );
            return true;
        }

        // Slim abandon update for an event we don't have folded (e.g. before our tail window)
        // carries no payload to display.
        if is_update && abandoned && event.get(kind.as_str()).is_none() {
            return false;
        }

        match kind.as_str() {
            "prompt" | "user" => {
                let body = event
                    .get("prompt")
                    .or_else(|| event.get("user"))
                    .and_then(Value::as_object);
                let text = extract_prompt_text(event, body);
                if text.trim().is_empty() {
                    return false;
                }
                let origin = body
                    .and_then(|b| non_empty_str(b, "origin"))
                    .or_else(|| non_empty_str(event, "origin"))
                    .map(str::to_owned);
                self.push_entry(
                    wire_id,
                    timestamp,
                    at,
                    seq,
                    abandoned,
                    FoldEntryKind::UserPrompt { text, origin },
                    false,
                );
                true
            }
            "say" | "assistant" | "reply" | "text" => {
                let text = extract_assistant_text(event, &kind);
                if text.trim().is_empty() {
                    return false;
                }
                self.push_entry(
                    wire_id,
                    timestamp,
                    at,
                    seq,
                    abandoned,
                    FoldEntryKind::AssistantText { text },
                    is_provisional,
                );
                true
            }
            "think" | "thinking" => {
                let body = event
                    .get("think")
                    .or_else(|| event.get("thinking"))
                    .and_then(Value::as_object);
                let text = extract_thinking_text(event, body);
                if text.trim().is_empty() {
                    return false;
                }
                self.push_entry(
                    wire_id,
                    timestamp,
                    at,
                    seq,
                    abandoned,
                    FoldEntryKind::Thinking { text },
                    false,
                );
                true
            }
            "tool" => {
                let Some(tool_obj) = event.get("tool").and_then(Value::as_object) else {
                    return false;
                };
                let call = parse_tool_call(&resolved_call_id, tool_obj, abandoned, omitted);
                self.push_tool_call(call, timestamp, at, seq);
                true
            }
            "system" => {
                let text = extract_system_text(event);
                if text.trim().is_empty() {
                    return false;
                }
                self.push_entry(
                    wire_id,
                    timestamp,
                    at,
                    seq,
                    abandoned,
                    FoldEntryKind::Notice {
                        text,
                        omitted: false,
                    },
                    false,
                );
                true
            }
            _ => false,
        }
    }

    /// Prepend an older history page fetched via `OP_TRANSCRIPT { tail: true, until: first_at }`
    /// without clobbering already-folded live tool results.
    pub fn prepend_history_page(
        &mut self,
        events: &[Map<String, Value>],
        first_at: Option<i64>,
        has_more: bool,
    ) -> bool {
        let mut temp = Self {
            next_entry_id: self.next_entry_id.max(1),
            last_at: -1,
            last_seq: -1,
            ..Self::default()
        };
        for ev in events {
            let _ = temp.apply_event_map(ev);
        }
        self.next_entry_id = temp.next_entry_id;

        let mut merged_any = false;
        let mut prepended: Vec<FoldEntry> = Vec::with_capacity(temp.entries.len());
        let mut prepended_wire_ids: Vec<(u64, String)> = Vec::new();

        for mut entry in temp.entries {
            let temp_wire_id = temp.wire_id_by_entry_id.remove(&entry.id);
            match &mut entry.kind {
                FoldEntryKind::ToolGroup { calls, .. } => {
                    let mut kept_calls = Vec::with_capacity(calls.len());
                    for older_call in calls.drain(..) {
                        if !older_call.call_id.is_empty() {
                            if let Some(&(live_entry_idx, live_call_idx)) =
                                self.tool_by_call_id.get(&older_call.call_id)
                            {
                                if self.merge_older_tool_call_into_live(
                                    live_entry_idx,
                                    live_call_idx,
                                    older_call,
                                ) {
                                    merged_any = true;
                                }
                                continue;
                            }
                        }
                        kept_calls.push(older_call);
                    }
                    if !kept_calls.is_empty() {
                        *calls = kept_calls;
                        prepended.push(entry);
                    }
                }
                _ => {
                    if let Some(ref wid) = temp_wire_id {
                        if self.entry_by_wire_id.contains_key(wid) {
                            // Already held in live fold; do not duplicate across page seams.
                            continue;
                        }
                        prepended_wire_ids.push((entry.id, wid.clone()));
                    }
                    prepended.push(entry);
                }
            }
        }

        let old_first_at = self.first_at;
        let old_has_more = self.has_more_history;
        let page_first_at = first_at.filter(|&a| a >= 0).or(temp.first_at);
        if let Some(pa) = page_first_at {
            self.first_at = Some(match self.first_at {
                Some(cur) => cur.min(pa),
                None => pa,
            });
        }
        self.has_more_history = has_more;

        // If the fold had no live cursor yet, adopt the page's trailing cursor.
        if self.last_at < 0 && temp.last_at >= 0 {
            self.last_at = temp.last_at;
            self.last_seq = temp.last_seq;
        }

        let prepended_any = !prepended.is_empty();
        if prepended_any {
            for (eid, wid) in prepended_wire_ids {
                self.wire_id_by_entry_id.insert(eid, wid);
            }
            prepended.append(&mut self.entries);
            self.entries = prepended;
            self.rebuild_indices();
        }

        let changed = prepended_any
            || merged_any
            || self.first_at != old_first_at
            || self.has_more_history != old_has_more;
        if changed {
            self.bump_generation();
        }
        changed
    }

    fn alloc_entry_id(&mut self) -> u64 {
        if self.next_entry_id == 0 {
            self.next_entry_id = 1;
        }
        let id = self.next_entry_id;
        self.next_entry_id = self.next_entry_id.wrapping_add(1).max(1);
        id
    }

    fn bump_generation(&mut self) {
        self.generation = self.generation.wrapping_add(1);
    }

    #[expect(
        clippy::too_many_arguments,
        reason = "internal helper builds a FoldEntry from decoded wire metadata"
    )]
    fn push_entry(
        &mut self,
        wire_id: String,
        timestamp: String,
        at: i64,
        seq: i64,
        abandoned: bool,
        kind: FoldEntryKind,
        is_provisional: bool,
    ) {
        let entry_id = self.alloc_entry_id();
        let entry_idx = self.entries.len();
        if !wire_id.is_empty() {
            self.entry_by_wire_id.insert(wire_id.clone(), entry_idx);
            self.wire_id_by_entry_id.insert(entry_id, wire_id);
        }
        if is_provisional {
            self.provisional_entry_ids.insert(entry_id);
        }
        self.entries.push(FoldEntry {
            id: entry_id,
            timestamp,
            at,
            seq,
            abandoned,
            kind,
        });
        self.bump_generation();
    }

    fn push_tool_call(&mut self, call: FoldToolCall, timestamp: String, at: i64, seq: i64) {
        let last_idx = self.entries.len().saturating_sub(1);
        if let Some(last) = self.entries.last_mut() {
            if let FoldEntryKind::ToolGroup { category, calls } = &mut last.kind {
                if *category == call.category {
                    let call_idx = calls.len();
                    if !call.call_id.is_empty() {
                        self.tool_by_call_id
                            .insert(call.call_id.clone(), (last_idx, call_idx));
                    }
                    calls.push(call);
                    self.bump_generation();
                    return;
                }
            }
        }
        let entry_id = self.alloc_entry_id();
        let entry_idx = self.entries.len();
        let category = call.category;
        if !call.call_id.is_empty() {
            self.tool_by_call_id
                .insert(call.call_id.clone(), (entry_idx, 0));
        }
        self.entries.push(FoldEntry {
            id: entry_id,
            timestamp,
            at,
            seq,
            abandoned: false,
            kind: FoldEntryKind::ToolGroup {
                category,
                calls: vec![call],
            },
        });
        self.bump_generation();
    }

    fn apply_tool_update_in_place(
        &mut self,
        entry_idx: usize,
        call_idx: usize,
        tool_obj: Option<&Map<String, Value>>,
        abandoned: bool,
        omitted: bool,
    ) -> bool {
        let Some(entry) = self.entries.get_mut(entry_idx) else {
            return false;
        };
        let FoldEntryKind::ToolGroup { category, calls } = &mut entry.kind else {
            return false;
        };
        let single_call_group = calls.len() == 1;
        let Some(call) = calls.get_mut(call_idx) else {
            return false;
        };

        let mut changed = false;

        // Per EVENTS.md: an omitted update marker carries no payload and MUST NOT blank the
        // previously folded tool call — only mark `omitted = true` (and `abandoned` if set).
        if omitted {
            if !call.omitted {
                call.omitted = true;
                changed = true;
            }
            if abandoned && call.status != FoldToolStatus::Abandoned {
                call.status = FoldToolStatus::Abandoned;
                changed = true;
            }
            return changed;
        }

        // Slim abandon-only update (`"op": "update", "abandoned": true` without `tool` body).
        if abandoned {
            if call.status != FoldToolStatus::Abandoned {
                call.status = FoldToolStatus::Abandoned;
                changed = true;
            }
            if tool_obj.is_none() {
                return changed;
            }
        }

        let Some(tool_obj) = tool_obj else {
            return changed;
        };

        if let Some(name) = non_empty_str(tool_obj, "name") {
            if call.name != name {
                call.name = name.to_owned();
                changed = true;
            }
        }
        if let Some(action) = non_empty_str(tool_obj, "action") {
            if call.action != action {
                call.action = action.to_owned();
                changed = true;
            }
        }
        let recomputed = classify_tool_category(&call.action, &call.name);
        if recomputed != FoldToolCategory::Other && call.category != recomputed {
            call.category = recomputed;
            if single_call_group && *category == FoldToolCategory::Other {
                *category = recomputed;
            }
            changed = true;
        }
        if let Some(target) = extract_tool_target(tool_obj) {
            if call.target != target {
                call.target = target;
                changed = true;
            }
        }
        if let Some(detail) = extract_tool_detail(tool_obj) {
            if call.detail != detail {
                call.detail = detail;
                changed = true;
            }
        }
        if !abandoned {
            if let Some(status_str) = tool_obj
                .get("result")
                .and_then(|r| r.get("status"))
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
            {
                let next_status = parse_tool_status(status_str);
                if call.status != next_status {
                    call.status = next_status;
                    changed = true;
                }
            }
        }
        if let Some(out) = tool_obj
            .get("result")
            .and_then(|r| r.get("output"))
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
        {
            if call.output.as_deref() != Some(out) {
                call.output = Some(out.to_owned());
                changed = true;
            }
        }
        if let Some((diff, is_patch)) = extract_tool_diff(tool_obj) {
            if (is_patch || call.file_diff.is_none()) && call.file_diff.as_deref() != Some(&diff) {
                call.file_diff = Some(diff);
                changed = true;
            }
        }
        for sub in extract_sub_sessions(tool_obj) {
            if !call.sub_sessions.contains(&sub) {
                call.sub_sessions.push(sub);
                changed = true;
            }
        }
        changed
    }

    #[expect(
        clippy::too_many_arguments,
        reason = "internal update helper mirrors decoded wire event metadata"
    )]
    fn apply_non_tool_update_in_place(
        &mut self,
        entry_idx: usize,
        kind: &str,
        event: &Map<String, Value>,
        at: i64,
        seq: i64,
        timestamp: &str,
        abandoned: bool,
        omitted: bool,
        is_provisional: bool,
    ) -> bool {
        let Some(entry) = self.entries.get_mut(entry_idx) else {
            return false;
        };

        // Omitted update marker must never blank existing content.
        if omitted {
            return false;
        }

        let mut changed = false;
        if abandoned && !entry.abandoned {
            entry.abandoned = true;
            changed = true;
        }
        if abandoned && event.get(kind).is_none() {
            return changed;
        }
        if !is_provisional && self.provisional_entry_ids.remove(&entry.id) {
            if at >= 0 {
                entry.at = at;
                entry.seq = seq;
            }
            if entry.timestamp.is_empty() && !timestamp.is_empty() {
                entry.timestamp = timestamp.to_owned();
            }
            changed = true;
        }

        match &mut entry.kind {
            FoldEntryKind::UserPrompt { text, origin } => {
                let body = event
                    .get("prompt")
                    .or_else(|| event.get("user"))
                    .and_then(Value::as_object);
                let next_text = extract_prompt_text(event, body);
                if !next_text.trim().is_empty() && *text != next_text {
                    *text = next_text;
                    changed = true;
                }
                if let Some(next_origin) = body
                    .and_then(|b| non_empty_str(b, "origin"))
                    .or_else(|| non_empty_str(event, "origin"))
                {
                    if origin.as_deref() != Some(next_origin) {
                        *origin = Some(next_origin.to_owned());
                        changed = true;
                    }
                }
            }
            FoldEntryKind::AssistantText { text } => {
                let next_text = extract_assistant_text(event, kind);
                if !next_text.trim().is_empty() && *text != next_text {
                    *text = next_text;
                    changed = true;
                }
            }
            FoldEntryKind::Thinking { text } => {
                let body = event
                    .get("think")
                    .or_else(|| event.get("thinking"))
                    .and_then(Value::as_object);
                let next_text = extract_thinking_text(event, body);
                if !next_text.trim().is_empty() && *text != next_text {
                    *text = next_text;
                    changed = true;
                }
            }
            FoldEntryKind::Notice { text, .. } => {
                let next_text = extract_system_text(event);
                if !next_text.trim().is_empty() && *text != next_text {
                    *text = next_text;
                    changed = true;
                }
            }
            FoldEntryKind::ToolGroup { .. } => {}
        }
        changed
    }

    /// Merge missing call-side metadata (`name`, `action`, `category`, `target`, `detail`,
    /// `file_diff`, `sub_sessions`) from an older history page's tool call into an already-held
    /// live tool call **without** clobbering settled live status/output/results.
    fn merge_older_tool_call_into_live(
        &mut self,
        entry_idx: usize,
        call_idx: usize,
        older: FoldToolCall,
    ) -> bool {
        let Some(entry) = self.entries.get_mut(entry_idx) else {
            return false;
        };
        let FoldEntryKind::ToolGroup { category, calls } = &mut entry.kind else {
            return false;
        };
        let single_call_group = calls.len() == 1;
        let Some(live) = calls.get_mut(call_idx) else {
            return false;
        };

        let mut changed = false;
        if live.name.is_empty() && !older.name.is_empty() {
            live.name = older.name;
            changed = true;
        }
        if live.action.is_empty() && !older.action.is_empty() {
            live.action = older.action;
            changed = true;
        }
        if live.category == FoldToolCategory::Other && older.category != FoldToolCategory::Other {
            live.category = older.category;
            if single_call_group && *category == FoldToolCategory::Other {
                *category = older.category;
            }
            changed = true;
        }
        if live.target.is_empty() && !older.target.is_empty() {
            live.target = older.target;
            changed = true;
        }
        if live.detail.is_empty() && !older.detail.is_empty() {
            live.detail = older.detail;
            changed = true;
        }
        // Keep settled live status (`Ok`, `Error`, `Abandoned`); only fill when live was `Running`.
        if live.status == FoldToolStatus::Running && older.status != FoldToolStatus::Running {
            live.status = older.status;
            changed = true;
        }
        if live.output.is_none() && older.output.is_some() {
            live.output = older.output;
            changed = true;
        }
        if live.file_diff.is_none() && older.file_diff.is_some() {
            live.file_diff = older.file_diff;
            changed = true;
        }
        for sub in older.sub_sessions {
            if !live.sub_sessions.contains(&sub) {
                live.sub_sessions.push(sub);
                changed = true;
            }
        }
        if older.omitted && !live.omitted {
            live.omitted = true;
            changed = true;
        }
        changed
    }

    fn rebuild_indices(&mut self) {
        self.entry_by_wire_id.clear();
        self.tool_by_call_id.clear();
        for (entry_idx, entry) in self.entries.iter().enumerate() {
            if let Some(wire_id) = self.wire_id_by_entry_id.get(&entry.id) {
                self.entry_by_wire_id.insert(wire_id.clone(), entry_idx);
            }
            if let FoldEntryKind::ToolGroup { calls, .. } = &entry.kind {
                for (call_idx, call) in calls.iter().enumerate() {
                    if !call.call_id.is_empty() {
                        self.tool_by_call_id
                            .insert(call.call_id.clone(), (entry_idx, call_idx));
                    }
                }
            }
        }
    }
}

/// Base file-generation prefix of an `rmuxai` `session_token` (`<file_gen>[@<origin>][;<prov>:<mac>]`).
///
/// Updates to the optional `;<prov>:<hmac>` suffix within the same transcript file keep the same
/// generation and must not reset the folded conversation.
pub(crate) fn token_generation(tok: &str) -> &str {
    tok.split(['@', ';']).next().unwrap_or("")
}

fn str_field<'a>(map: &'a Map<String, Value>, key: &str) -> &'a str {
    map.get(key).and_then(Value::as_str).unwrap_or("").trim()
}

fn non_empty_str<'a>(map: &'a Map<String, Value>, key: &str) -> Option<&'a str> {
    map.get(key)
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
}

fn is_provisional_event(event: &Map<String, Value>) -> bool {
    event
        .get("say")
        .and_then(|s| s.get("provisional"))
        .and_then(Value::as_bool)
        .unwrap_or(false)
        || event
            .get("provisional")
            .and_then(Value::as_bool)
            .unwrap_or(false)
}

fn classify_tool_category(action: &str, name: &str) -> FoldToolCategory {
    if !action.trim().is_empty() {
        FoldToolCategory::from_wire_action(action)
    } else {
        FoldToolCategory::from_tool_name(name)
    }
}

fn parse_tool_status(status: &str) -> FoldToolStatus {
    match status.trim().to_ascii_lowercase().as_str() {
        "ok" | "done" | "success" | "succeeded" | "completed" => FoldToolStatus::Ok,
        "error" | "err" | "failed" | "fail" | "interrupted" => FoldToolStatus::Error,
        "abandoned" => FoldToolStatus::Abandoned,
        _ => FoldToolStatus::Running,
    }
}

fn resolve_tool_call_id(event: &Map<String, Value>, tool: Option<&Map<String, Value>>) -> String {
    if let Some(id) = non_empty_str(event, "id") {
        return id.to_owned();
    }
    if let Some(tool) = tool {
        if let Some(id) = non_empty_str(tool, "call_id").or_else(|| non_empty_str(tool, "id")) {
            return id.to_owned();
        }
    }
    String::new()
}

fn extract_tool_target(tool: &Map<String, Value>) -> Option<String> {
    if let Some(t) = non_empty_str(tool, "target") {
        return Some(t.to_owned());
    }
    let input = tool.get("input").and_then(Value::as_object)?;
    for key in [
        "file_path",
        "path",
        "Path",
        "AbsolutePath",
        "TargetFile",
        "notebook_path",
    ] {
        if let Some(v) = non_empty_str(input, key) {
            return Some(v.to_owned());
        }
    }
    None
}

fn extract_tool_detail(tool: &Map<String, Value>) -> Option<String> {
    if let Some(d) = non_empty_str(tool, "detail").or_else(|| non_empty_str(tool, "summary")) {
        return Some(d.to_owned());
    }
    let input = tool.get("input").and_then(Value::as_object)?;
    for key in [
        "command",
        "CommandLine",
        "pattern",
        "Pattern",
        "query",
        "Query",
        "url",
        "Url",
        "description",
        "prompt",
        "toolSummary",
    ] {
        if let Some(v) = non_empty_str(input, key) {
            return Some(v.to_owned());
        }
    }
    None
}

/// Extracts `(diff_or_file_preview, is_explicit_patch)` from a wire `tool` object.
fn extract_tool_diff(tool: &Map<String, Value>) -> Option<(String, bool)> {
    if let Some(patch) = tool
        .get("meta")
        .and_then(|m| m.get("patch"))
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
    {
        return Some((patch.to_owned(), true));
    }
    for key in ["file_diff", "diff"] {
        if let Some(d) = tool
            .get(key)
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
        {
            return Some((d.to_owned(), true));
        }
    }
    if let Some(text) = tool
        .get("file")
        .and_then(|f| f.get("text"))
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
    {
        return Some((text.to_owned(), false));
    }
    None
}

fn extract_sub_sessions(tool: &Map<String, Value>) -> Vec<String> {
    tool.get("sub_sessions")
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .filter_map(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_owned)
                .collect()
        })
        .unwrap_or_default()
}

fn parse_tool_call(
    call_id: &str,
    tool: &Map<String, Value>,
    abandoned: bool,
    omitted: bool,
) -> FoldToolCall {
    let name = str_field(tool, "name").to_owned();
    let action = str_field(tool, "action").to_owned();
    let category = classify_tool_category(&action, &name);
    let target = extract_tool_target(tool).unwrap_or_default();
    let detail = extract_tool_detail(tool).unwrap_or_default();
    let status = if abandoned {
        FoldToolStatus::Abandoned
    } else {
        tool.get("result")
            .and_then(|r| r.get("status"))
            .and_then(Value::as_str)
            .map(parse_tool_status)
            .unwrap_or(FoldToolStatus::Running)
    };
    let output = tool
        .get("result")
        .and_then(|r| r.get("output"))
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .map(str::to_owned);
    let file_diff = extract_tool_diff(tool).map(|(d, _)| d);
    let sub_sessions = extract_sub_sessions(tool);

    FoldToolCall {
        call_id: call_id.to_owned(),
        name,
        action,
        category,
        target,
        detail,
        status,
        output,
        file_diff,
        sub_sessions,
        omitted,
    }
}

fn extract_prompt_text(event: &Map<String, Value>, body: Option<&Map<String, Value>>) -> String {
    if let Some(b) = body {
        if let Some(t) = b
            .get("text")
            .and_then(Value::as_str)
            .filter(|s| !s.trim().is_empty())
        {
            return t.trim().to_owned();
        }
        if let Some(c) = non_empty_str(b, "command") {
            return c.to_owned();
        }
    }
    event
        .get("text")
        .and_then(Value::as_str)
        .map(str::trim)
        .unwrap_or("")
        .to_owned()
}

fn extract_assistant_text(event: &Map<String, Value>, kind: &str) -> String {
    if let Some(val) = event.get(kind) {
        if let Some(obj) = val.as_object() {
            if let Some(t) = obj.get("text").and_then(Value::as_str) {
                return t.trim().to_owned();
            }
        } else if let Some(s) = val.as_str() {
            return s.trim().to_owned();
        }
    }
    for key in ["say", "assistant", "reply", "text"] {
        if let Some(val) = event.get(key) {
            if let Some(s) = val.as_str() {
                if !s.trim().is_empty() {
                    return s.trim().to_owned();
                }
            } else if let Some(t) = val.get("text").and_then(Value::as_str) {
                if !t.trim().is_empty() {
                    return t.trim().to_owned();
                }
            }
        }
    }
    String::new()
}

fn extract_thinking_text(event: &Map<String, Value>, body: Option<&Map<String, Value>>) -> String {
    if let Some(b) = body {
        if let Some(t) = b
            .get("text")
            .and_then(Value::as_str)
            .filter(|s| !s.trim().is_empty())
        {
            return t.trim().to_owned();
        }
        if b.get("redacted").and_then(Value::as_bool).unwrap_or(false) {
            return "[redacted thinking]".to_owned();
        }
    }
    event
        .get("text")
        .and_then(Value::as_str)
        .map(str::trim)
        .unwrap_or("")
        .to_owned()
}

fn extract_system_text(event: &Map<String, Value>) -> String {
    if let Some(sys) = event.get("system").and_then(Value::as_object) {
        if let Some(t) = sys
            .get("text")
            .and_then(Value::as_str)
            .filter(|s| !s.trim().is_empty())
        {
            return t.trim().to_owned();
        }
        let subtype = str_field(sys, "subtype");
        if subtype == "model_fallback" {
            if let Some(data) = sys.get("data").and_then(Value::as_object) {
                let from = str_field(data, "from");
                let to = str_field(data, "to");
                if !from.is_empty() || !to.is_empty() {
                    return format!("Model fallback: {from} -> {to}");
                }
            }
        }
        if !subtype.is_empty() {
            return subtype.to_owned();
        }
    }
    event
        .get("text")
        .and_then(Value::as_str)
        .map(str::trim)
        .unwrap_or("")
        .to_owned()
}

fn format_omitted_notice(event: &Map<String, Value>) -> String {
    let reason = non_empty_str(event, "omitted_reason")
        .or_else(|| non_empty_str(event, "text"))
        .unwrap_or("omitted event");
    let count = event.get("omitted_events").and_then(Value::as_u64);
    let bytes = event.get("omitted_bytes").and_then(Value::as_u64);
    match (count, bytes) {
        (Some(n), _) if n > 0 => format!("Omitted {n} events ({reason})"),
        (_, Some(b)) if b > 0 => format!("{reason} ({b} bytes)"),
        _ => reason.to_owned(),
    }
}

/// Formats an RFC 3339 wire timestamp into local `HH:MM:SS` (falling back to the `T` time prefix).
fn format_event_timestamp(ts: &str) -> String {
    if ts.is_empty() {
        return String::new();
    }
    if let Ok(parsed) = ts.parse::<jiff::Timestamp>() {
        return parsed
            .to_zoned_datetime(jiff::tz::TimeZone::system())
            .strftime("%H:%M:%S")
            .to_string();
    }
    if let Some((_, rest)) = ts.split_once('T') {
        let time_part = rest.split(['Z', 'z', '+', '-', '.']).next().unwrap_or(rest);
        return time_part.chars().take(8).collect();
    }
    String::new()
}

#[cfg(test)]
mod tests {
    use agent_wire::{
        TranscriptSession, TranscriptStreamEnd, TranscriptStreamError, TranscriptStreamFrame,
        TranscriptStreamSession, TranscriptStreamSessionChanged,
    };
    use serde_json::{json, Map, Value};

    use super::*;

    fn obj(v: Value) -> Map<String, Value> {
        v.as_object().expect("json object").clone()
    }

    #[test]
    fn session_frame_records_metadata_and_resets_only_on_generation_or_session_change() {
        let mut fold = TranscriptFold::new();
        let f1 = TranscriptStreamFrame::Session(TranscriptStreamSession {
            session: TranscriptSession {
                session_id: "sess-1".into(),
                harness: "claude".into(),
                ..TranscriptSession::default()
            },
            session_token: "gen1@200".into(),
            scrubbed: true,
            first_at: 200,
            has_earlier: true,
        });
        assert!(fold.apply_frame(&f1));
        assert_eq!(fold.session_id, "sess-1");
        assert_eq!(fold.harness, "claude");
        assert_eq!(fold.session_token, "gen1@200");
        assert_eq!(fold.first_at, Some(200));
        assert!(fold.has_more_history);
        let gen_after_s1 = fold.generation;

        assert!(fold.apply_event_map(&obj(json!({
            "id": "p1",
            "at": 200,
            "seq": 0,
            "kind": "prompt",
            "prompt": { "text": "hello", "origin": "human" }
        }))));
        assert_eq!(fold.entries.len(), 1);

        // Provisional cursor suffix update within same file_gen must NOT reset entries.
        let f_prov_tok = TranscriptStreamFrame::Session(TranscriptStreamSession {
            session: TranscriptSession {
                session_id: "sess-1".into(),
                harness: "claude".into(),
                ..TranscriptSession::default()
            },
            session_token: "gen1@200;p1:deadbeef".into(),
            scrubbed: true,
            first_at: -1,
            has_earlier: false,
        });
        assert!(fold.apply_frame(&f_prov_tok));
        assert_eq!(fold.entries.len(), 1);
        assert_eq!(fold.session_token, "gen1@200;p1:deadbeef");
        assert_eq!(fold.first_at, Some(200));
        assert!(fold.has_more_history);

        // Switching to a new file generation resets entries cleanly.
        let f2 = TranscriptStreamFrame::Session(TranscriptStreamSession {
            session: TranscriptSession {
                session_id: "sess-2".into(),
                harness: "agy".into(),
                ..TranscriptSession::default()
            },
            session_token: "gen2".into(),
            scrubbed: true,
            first_at: 0,
            has_earlier: false,
        });
        assert!(fold.apply_frame(&f2));
        assert!(fold.entries.is_empty());
        assert_eq!(fold.session_id, "sess-2");
        assert_eq!(fold.harness, "agy");
        assert_eq!(fold.first_at, Some(0));
        assert!(!fold.has_more_history);
        assert_eq!(fold.last_at, -1);
        assert_eq!(fold.last_seq, -1);
        assert!(fold.generation > gen_after_s1);
    }

    #[test]
    fn handles_all_event_kinds_tool_grouping_in_place_updates_and_abandoned_omitted() {
        let mut fold = TranscriptFold::new();

        // 1. User prompt (supports both wire "prompt" and alias "user")
        assert!(fold.apply_frame(&TranscriptStreamFrame::Event(obj(json!({
            "id": "e1",
            "at": 100,
            "seq": 0,
            "ts": "2026-12-28T10:15:30Z",
            "kind": "prompt",
            "prompt": { "text": "Fix the bug", "origin": "human" }
        })))));

        // 2. Thinking block
        assert!(fold.apply_frame(&TranscriptStreamFrame::Event(obj(json!({
            "id": "e2",
            "at": 200,
            "seq": 1,
            "kind": "think",
            "think": { "text": "Let me inspect the files first." }
        })))));

        // 3. Consecutive Read tools group into ONE ToolGroup(Read); second uses name fallback
        assert!(fold.apply_frame(&TranscriptStreamFrame::Event(obj(json!({
            "id": "tool_1",
            "at": 300,
            "seq": 2,
            "kind": "tool",
            "tool": {
                "name": "Read",
                "action": "read",
                "target": "src/lib.rs",
                "result": { "status": "pending" }
            }
        })))));
        assert!(fold.apply_frame(&TranscriptStreamFrame::Event(obj(json!({
            "id": "tool_2",
            "at": 350,
            "seq": 3,
            "kind": "tool",
            "tool": {
                "name": "read_file",
                "action": "",
                "input": { "Path": "Cargo.toml" }
            }
        })))));

        // 4. Different category starts a new ToolGroup(Edit)
        assert!(fold.apply_frame(&TranscriptStreamFrame::Event(obj(json!({
            "id": "tool_3",
            "at": 400,
            "seq": 4,
            "kind": "tool",
            "tool": {
                "name": "Edit",
                "action": "edit",
                "target": "src/lib.rs",
                "meta": { "patch": "@@ -1 +1 @@\n-old\n+new" }
            }
        })))));

        // 5. Result update for earlier tool_1 updates IN PLACE without duplicating or breaking group
        assert!(fold.apply_frame(&TranscriptStreamFrame::Event(obj(json!({
            "id": "tool_1",
            "op": "update",
            "at": 450,
            "seq": 5,
            "kind": "tool",
            "tool": {
                "name": "Read",
                "action": "read",
                "result": { "status": "ok", "output": "fn main() {}" },
                "sub_sessions": ["sub-a"]
            }
        })))));

        // 6. Omitted update for tool_1 sets omitted=true WITHOUT blanking output/target
        assert!(fold.apply_frame(&TranscriptStreamFrame::Event(obj(json!({
            "id": "tool_1",
            "op": "update",
            "at": 460,
            "seq": 6,
            "kind": "tool",
            "omitted": true,
            "omitted_bytes": 999999,
            "omitted_reason": "omitted: too large for one page"
        })))));

        // 7. Slim abandon update for tool_2 marks it Abandoned without blanking target/name
        assert!(fold.apply_frame(&TranscriptStreamFrame::Event(obj(json!({
            "id": "tool_2",
            "op": "update",
            "at": 470,
            "seq": 7,
            "kind": "tool",
            "abandoned": true
        })))));

        // 8. Assistant reply ("say")
        assert!(fold.apply_frame(&TranscriptStreamFrame::Event(obj(json!({
            "id": "e_say",
            "at": 500,
            "seq": 8,
            "kind": "say",
            "say": { "text": "Done! Fixed the bug.", "final": true }
        })))));

        // 9. Omitted standalone event + System notice
        assert!(fold.apply_frame(&TranscriptStreamFrame::Event(obj(json!({
            "id": "line-42",
            "at": 600,
            "seq": 9,
            "kind": "omitted",
            "omitted": true,
            "omitted_bytes": 123456,
            "omitted_reason": "omitted: too large for one page"
        })))));
        assert!(fold.apply_frame(&TranscriptStreamFrame::Event(obj(json!({
            "id": "sys-1",
            "at": 700,
            "seq": 10,
            "kind": "system",
            "system": { "subtype": "model_fallback", "data": { "from": "a", "to": "b" } }
        })))));

        assert_eq!(fold.entries.len(), 7);
        assert!(matches!(
            &fold.entries[0].kind,
            FoldEntryKind::UserPrompt { text, origin }
                if text == "Fix the bug" && origin.as_deref() == Some("human")
        ));
        assert!(matches!(
            &fold.entries[1].kind,
            FoldEntryKind::Thinking { text } if text == "Let me inspect the files first."
        ));
        match &fold.entries[2].kind {
            FoldEntryKind::ToolGroup { category, calls } => {
                assert_eq!(*category, FoldToolCategory::Read);
                assert_eq!(calls.len(), 2);
                assert_eq!(calls[0].call_id, "tool_1");
                assert_eq!(calls[0].target, "src/lib.rs");
                assert_eq!(calls[0].status, FoldToolStatus::Ok);
                assert_eq!(calls[0].output.as_deref(), Some("fn main() {}"));
                assert_eq!(calls[0].sub_sessions, vec!["sub-a"]);
                assert!(calls[0].omitted);

                assert_eq!(calls[1].call_id, "tool_2");
                assert_eq!(calls[1].target, "Cargo.toml");
                assert_eq!(calls[1].status, FoldToolStatus::Abandoned);
            }
            other => panic!("expected Read ToolGroup, got {other:?}"),
        }
        match &fold.entries[3].kind {
            FoldEntryKind::ToolGroup { category, calls } => {
                assert_eq!(*category, FoldToolCategory::Edit);
                assert_eq!(calls.len(), 1);
                assert_eq!(
                    calls[0].file_diff.as_deref(),
                    Some("@@ -1 +1 @@\n-old\n+new")
                );
            }
            other => panic!("expected Edit ToolGroup, got {other:?}"),
        }
        assert!(matches!(
            &fold.entries[4].kind,
            FoldEntryKind::AssistantText { text } if text == "Done! Fixed the bug."
        ));
        assert!(matches!(
            &fold.entries[5].kind,
            FoldEntryKind::Notice { omitted: true, text } if text.contains("123456 bytes")
        ));
        assert!(matches!(
            &fold.entries[6].kind,
            FoldEntryKind::Notice { omitted: false, text } if text == "Model fallback: a -> b"
        ));
    }

    #[test]
    fn monotonic_at_seq_dedup_skips_reconnect_duplicates() {
        let mut fold = TranscriptFold::new();
        let e0 = obj(json!({
            "id": "m0", "at": 100, "seq": 0, "kind": "prompt",
            "prompt": { "text": "first" }
        }));
        let e1 = obj(json!({
            "id": "m1", "at": 100, "seq": 1, "kind": "say",
            "say": { "text": "second" }
        }));
        let e2 = obj(json!({
            "id": "m2", "at": 200, "seq": 2, "kind": "say",
            "say": { "text": "third" }
        }));

        assert!(fold.apply_event_map(&e0));
        assert!(fold.apply_event_map(&e1));
        assert_eq!((fold.last_at, fold.last_seq), (100, 1));
        let gen_before = fold.generation;

        // Replayed events at earlier or equal (at, seq) are ignored.
        assert!(!fold.apply_event_map(&e0));
        assert!(!fold.apply_event_map(&e1));
        assert!(!fold.apply_event_map(&obj(json!({
            "id": "m_old", "at": 50, "seq": 99, "kind": "say",
            "say": { "text": "stale" }
        }))));
        assert_eq!(fold.generation, gen_before);
        assert_eq!(fold.entries.len(), 2);

        // Strictly advancing (at, seq) applies cleanly.
        assert!(fold.apply_event_map(&e2));
        assert_eq!(fold.entries.len(), 3);
        assert_eq!((fold.last_at, fold.last_seq), (200, 2));
    }

    #[test]
    fn session_changed_end_and_error_frames_update_fold_and_bump_generation() {
        let mut fold = TranscriptFold::new();
        assert!(fold.apply_event_map(&obj(json!({
            "id": "p1", "at": 10, "seq": 0, "kind": "user",
            "user": { "text": "hi" }
        }))));
        let g1 = fold.generation;

        assert!(fold.apply_frame(&TranscriptStreamFrame::SessionChanged(
            TranscriptStreamSessionChanged {
                session: TranscriptSession {
                    session_id: "sess-new".into(),
                    harness: "claude".into(),
                    ..TranscriptSession::default()
                },
                session_token: "tok-new".into(),
                from: -1,
                scrubbed: true,
            }
        )));
        assert!(fold.entries.is_empty());
        assert_eq!(fold.session_id, "sess-new");
        assert_eq!(fold.session_token, "tok-new");
        assert_eq!(fold.last_at, -1);
        assert!(fold.generation > g1);

        let g2 = fold.generation;
        assert!(
            fold.apply_frame(&TranscriptStreamFrame::End(TranscriptStreamEnd {
                reason: "finished".into(),
            }))
        );
        assert!(fold.ended);
        assert_eq!(fold.end_reason.as_deref(), Some("finished"));
        assert!(fold.generation > g2);

        let g3 = fold.generation;
        assert!(
            fold.apply_frame(&TranscriptStreamFrame::Error(TranscriptStreamError {
                code: "io".into(),
                message: "transcript unreadable".into(),
            }))
        );
        assert_eq!(
            fold.last_error.as_deref(),
            Some("io: transcript unreadable")
        );
        assert!(fold.generation > g3);
    }

    #[test]
    fn prepend_history_page_preserves_held_live_tool_results_and_merges_call_metadata() {
        let mut fold = TranscriptFold::new();
        // Tail opened at byte 4000 with an orphan tool result update (empty name/target) and a reply.
        assert!(
            fold.apply_frame(&TranscriptStreamFrame::Session(TranscriptStreamSession {
                session: TranscriptSession {
                    session_id: "s1".into(),
                    harness: "claude".into(),
                    ..TranscriptSession::default()
                },
                session_token: "gen1@fa0".into(),
                scrubbed: true,
                first_at: 4000,
                has_earlier: true,
            }))
        );
        assert!(fold.apply_event_map(&obj(json!({
            "id": "call_seam",
            "op": "update",
            "at": 4000,
            "seq": 0,
            "kind": "tool",
            "tool": {
                "name": "",
                "action": "",
                "result": { "status": "ok", "output": "live result bytes" },
                "sub_sessions": ["live-sub"]
            }
        }))));
        assert!(fold.apply_event_map(&obj(json!({
            "id": "live_reply",
            "at": 4500,
            "seq": 1,
            "kind": "say",
            "say": { "text": "All done." }
        }))));
        let live_tool_block_id = fold.entries[0].id;
        let live_reply_block_id = fold.entries[1].id;

        // Prepend older page (bytes 1000..4000) containing original pending add for `call_seam`
        // plus an earlier prompt and completed tool call.
        let older_events = vec![
            obj(json!({
                "id": "old_prompt",
                "at": 1000,
                "seq": 0,
                "kind": "prompt",
                "prompt": { "text": "Inspect Cargo.toml", "origin": "human" }
            })),
            obj(json!({
                "id": "call_old",
                "at": 1500,
                "seq": 1,
                "kind": "tool",
                "tool": {
                    "name": "Read",
                    "action": "read",
                    "target": "Cargo.toml",
                    "result": { "status": "ok", "output": "[package]" }
                }
            })),
            obj(json!({
                "id": "call_seam",
                "op": "add",
                "at": 2000,
                "seq": 2,
                "kind": "tool",
                "tool": {
                    "name": "Read",
                    "action": "read",
                    "target": "src/lib.rs",
                    "detail": "lines 1-50",
                    "result": { "status": "pending" }
                }
            })),
        ];

        assert!(fold.prepend_history_page(&older_events, Some(1000), false));
        assert_eq!(fold.first_at, Some(1000));
        assert!(!fold.has_more_history);
        assert_eq!((fold.last_at, fold.last_seq), (4500, 1));
        assert_eq!(fold.entries.len(), 4);

        // Prepended entries come first with unique IDs; live entries retain their original IDs.
        assert!(matches!(
            &fold.entries[0].kind,
            FoldEntryKind::UserPrompt { text, .. } if text == "Inspect Cargo.toml"
        ));
        match &fold.entries[1].kind {
            FoldEntryKind::ToolGroup { category, calls } => {
                assert_eq!(*category, FoldToolCategory::Read);
                assert_eq!(calls.len(), 1);
                assert_eq!(calls[0].call_id, "call_old");
            }
            other => panic!("expected older Read group, got {other:?}"),
        }
        assert_eq!(fold.entries[2].id, live_tool_block_id);
        match &fold.entries[2].kind {
            FoldEntryKind::ToolGroup { category, calls } => {
                assert_eq!(*category, FoldToolCategory::Read);
                assert_eq!(calls.len(), 1);
                let c = &calls[0];
                assert_eq!(c.call_id, "call_seam");
                // Call metadata merged from older page:
                assert_eq!(c.name, "Read");
                assert_eq!(c.target, "src/lib.rs");
                assert_eq!(c.detail, "lines 1-50");
                // Live result preserved untouched:
                assert_eq!(c.status, FoldToolStatus::Ok);
                assert_eq!(c.output.as_deref(), Some("live result bytes"));
                assert_eq!(c.sub_sessions, vec!["live-sub"]);
            }
            other => panic!("expected merged live ToolGroup, got {other:?}"),
        }
        assert_eq!(fold.entries[3].id, live_reply_block_id);
    }

    #[test]
    fn provisional_reply_confirms_in_place_and_drops_on_reconnect_if_unconfirmed() {
        let mut fold = TranscriptFold::new();
        assert!(fold.apply_event_map(&obj(json!({
            "id": "turn1#final",
            "op": "add",
            "at": 500,
            "seq": 3,
            "kind": "say",
            "say": { "text": "Provisional answer", "final": true, "provisional": true }
        }))));
        // Provisional does not advance cursor.
        assert_eq!((fold.last_at, fold.last_seq), (-1, -1));
        assert_eq!(fold.entries.len(), 1);
        let id1 = fold.entries[0].id;

        // Confirmed update lands at (500, 3), updates in place, and advances cursor.
        assert!(fold.apply_event_map(&obj(json!({
            "id": "turn1#final",
            "op": "update",
            "at": 500,
            "seq": 3,
            "kind": "say",
            "say": { "text": "Confirmed answer", "final": true, "provisional": false }
        }))));
        assert_eq!(fold.entries.len(), 1);
        assert_eq!(fold.entries[0].id, id1);
        assert_eq!((fold.last_at, fold.last_seq), (500, 3));
        assert!(!fold.drop_provisional_entries());

        // Add another unconfirmed provisional reply and simulate reconnect drop.
        assert!(fold.apply_event_map(&obj(json!({
            "id": "turn2#final",
            "op": "add",
            "at": 600,
            "seq": 4,
            "kind": "say",
            "say": { "text": "Pending", "final": true, "provisional": true }
        }))));
        assert_eq!(fold.entries.len(), 2);
        assert!(fold.drop_provisional_entries());
        assert_eq!(fold.entries.len(), 1);
        assert_eq!(fold.entries[0].id, id1);
    }

    #[test]
    fn aliases_redacted_thinking_and_tool_name_fallback_classify_cleanly() {
        let mut fold = TranscriptFold::new();
        assert!(fold.apply_event_map(&obj(json!({
            "id": "u1", "kind": "user", "user": { "text": "hello", "origin": "peer" }
        }))));
        assert!(fold.apply_event_map(&obj(json!({
            "id": "th1", "kind": "thinking", "thinking": { "redacted": true }
        }))));
        assert!(fold.apply_event_map(&obj(json!({
            "id": "a1", "kind": "assistant", "assistant": { "text": "answer 1" }
        }))));
        assert!(fold.apply_event_map(&obj(json!({
            "id": "a2", "kind": "reply", "reply": { "text": "answer 2" }
        }))));
        assert!(fold.apply_event_map(&obj(json!({
            "id": "a3", "kind": "text", "text": "answer 3"
        }))));
        assert_eq!(fold.entries.len(), 5);
        assert!(matches!(
            &fold.entries[0].kind,
            FoldEntryKind::UserPrompt { text, origin }
                if text == "hello" && origin.as_deref() == Some("peer")
        ));
        assert!(matches!(
            &fold.entries[1].kind,
            FoldEntryKind::Thinking { text } if text == "[redacted thinking]"
        ));
        assert!(matches!(
            &fold.entries[2].kind,
            FoldEntryKind::AssistantText { text } if text == "answer 1"
        ));
        assert!(matches!(
            &fold.entries[3].kind,
            FoldEntryKind::AssistantText { text } if text == "answer 2"
        ));
        assert!(matches!(
            &fold.entries[4].kind,
            FoldEntryKind::AssistantText { text } if text == "answer 3"
        ));

        assert_eq!(
            FoldToolCategory::from_tool_name("Read"),
            FoldToolCategory::Read
        );
        assert_eq!(
            FoldToolCategory::from_tool_name("replace_file_content"),
            FoldToolCategory::Edit
        );
        assert_eq!(
            FoldToolCategory::from_tool_name("write_to_file"),
            FoldToolCategory::Write
        );
        assert_eq!(
            FoldToolCategory::from_tool_name("run_command"),
            FoldToolCategory::Command
        );
        assert_eq!(
            FoldToolCategory::from_tool_name("grep_search"),
            FoldToolCategory::Search
        );
        assert_eq!(
            FoldToolCategory::from_tool_name("invoke_subagent"),
            FoldToolCategory::Agent
        );
        assert_eq!(
            FoldToolCategory::from_tool_name("search_web"),
            FoldToolCategory::Web
        );
        assert_eq!(
            FoldToolCategory::from_tool_name("unknown_custom_op"),
            FoldToolCategory::Other
        );
    }

    #[test]
    fn slim_abandon_updates_mark_prompt_say_and_think_entries_abandoned() {
        let mut fold = TranscriptFold::new();
        assert!(fold.apply_event_map(&obj(json!({
            "id": "p1",
            "at": 100,
            "seq": 0,
            "kind": "prompt",
            "prompt": { "text": "Original prompt" }
        }))));
        assert!(fold.apply_event_map(&obj(json!({
            "id": "t1",
            "at": 100,
            "seq": 1,
            "kind": "think",
            "think": { "text": "Draft thoughts" }
        }))));
        assert!(fold.apply_event_map(&obj(json!({
            "id": "s1",
            "at": 100,
            "seq": 2,
            "kind": "say",
            "say": { "text": "Draft reply" }
        }))));
        assert!(fold.entries.iter().all(|e| !e.abandoned));

        // Slim abandon-only updates carry no nested body yet must mark each entry abandoned
        // without blanking its text.
        assert!(fold.apply_event_map(&obj(json!({
            "op": "update",
            "id": "p1",
            "at": 200,
            "seq": 0,
            "kind": "prompt",
            "abandoned": true
        }))));
        assert!(fold.apply_event_map(&obj(json!({
            "op": "update",
            "id": "t1",
            "at": 200,
            "seq": 1,
            "kind": "think",
            "abandoned": true
        }))));
        assert!(fold.apply_event_map(&obj(json!({
            "op": "update",
            "id": "s1",
            "at": 200,
            "seq": 2,
            "kind": "say",
            "abandoned": true
        }))));
        assert!(fold.entries.iter().all(|e| e.abandoned));
        assert!(matches!(
            &fold.entries[0].kind,
            FoldEntryKind::UserPrompt { text, .. } if text == "Original prompt"
        ));
        assert!(matches!(
            &fold.entries[1].kind,
            FoldEntryKind::Thinking { text } if text == "Draft thoughts"
        ));
        assert!(matches!(
            &fold.entries[2].kind,
            FoldEntryKind::AssistantText { text } if text == "Draft reply"
        ));
    }

    #[test]
    fn equal_at_dedup_rejects_replayed_non_idempotent_append_events() {
        let mut fold = TranscriptFold::new();
        // Events without wire ids append unconditionally unless `(at, seq)` dedup drops them.
        assert!(fold.apply_event_map(&obj(json!({
            "at": 1000,
            "seq": 0,
            "kind": "prompt",
            "prompt": { "text": "first at 1000" }
        }))));
        assert!(fold.apply_event_map(&obj(json!({
            "at": 1000,
            "seq": 1,
            "kind": "say",
            "say": { "text": "second at 1000" }
        }))));
        assert_eq!(fold.entries.len(), 2);

        // Replaying equal-`at` events with `seq <= last_seq` (or absent `seq`) must be dropped.
        assert!(!fold.apply_event_map(&obj(json!({
            "at": 1000,
            "seq": 0,
            "kind": "prompt",
            "prompt": { "text": "first at 1000" }
        }))));
        assert!(!fold.apply_event_map(&obj(json!({
            "at": 1000,
            "seq": 1,
            "kind": "say",
            "say": { "text": "second at 1000" }
        }))));
        assert!(!fold.apply_event_map(&obj(json!({
            "at": 1000,
            "kind": "say",
            "say": { "text": "no-seq replay at 1000" }
        }))));
        assert_eq!(fold.entries.len(), 2);

        // Strictly higher `seq` at the same `at` is accepted.
        assert!(fold.apply_event_map(&obj(json!({
            "at": 1000,
            "seq": 2,
            "kind": "say",
            "say": { "text": "third at 1000" }
        }))));
        assert_eq!(fold.entries.len(), 3);
    }
}
