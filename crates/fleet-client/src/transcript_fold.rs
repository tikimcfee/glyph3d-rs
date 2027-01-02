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
            "task" | "agent" | "send" | "ask" | "skill" | "swarm" | "read_board"
            | "post_message" | "swarm_wait" | "schedule" => Self::Agent,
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
            "grep_search" | "find_by_name" | "list_dir" | "find_files" | "codebase_search"
            | "toolsearch" => Self::Search,
            "invoke_subagent" | "send_message" | "define_subagent" | "manage_subagents"
            | "manage_task" | "agentswarm" | "workflow" | "askuserquestion" | "ask_question"
            | "swarm" | "read_board" | "post_message" | "swarm_wait" | "schedule" => Self::Agent,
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
            Self::Other => "Misc",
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

/// High-level semantic classification of a transcript prompt's sender/origin.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PromptOriginClass {
    #[default]
    Human,
    Peer,
    TaskNotification,
    System,
}

const MAX_PROMPT_SUMMARY_CHARS: usize = 110;

/// Classify a prompt entry into [`PromptOriginClass`] from its wire `origin` tag and raw `text`.
#[must_use]
pub fn classify_prompt_origin(origin: Option<&str>, text: &str) -> PromptOriginClass {
    let norm_origin = origin
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_ascii_lowercase);
    let origin_ref = norm_origin.as_deref();

    let trimmed = text.trim_start();
    let (has_whole_handover, unwrapped) = strip_delivery_wrappers_meta(trimmed);

    // 1. `<task-notification>`, scrubbed `⟦task-notification:...⟧`, or explicit `task-notification` origin.
    if origin_ref == Some("task-notification")
        || is_task_notification_prefix(trimmed)
        || is_task_notification_prefix(unwrapped)
    {
        return PromptOriginClass::TaskNotification;
    }

    // 2. `<SYSTEM_MESSAGE>` / `"The following is a <SYSTEM_MESSAGE>"` wrapper.
    if is_system_message_wrapper(trimmed) || is_system_message_wrapper(unwrapped) {
        if is_task_finish_payload(text) {
            return PromptOriginClass::TaskNotification;
        }
        return PromptOriginClass::System;
    }

    // 3. Coalesced multi-message delivery batches (`N messages arrived while you were working...`):
    //    classify across all non-superseded sections so pure human / human+reconciler batches stay
    //    `Human`, pure reconciler batches land in `System`, and mixed peer/unverified batches
    //    never spoof `Human` (and explicit `peer` wire origin never upgrades to `Human`).
    if let Some(batch_class) = classify_coalesced_batch(trimmed) {
        if batch_class == PromptOriginClass::Human && origin_ref == Some("peer") {
            return PromptOriginClass::Peer;
        }
        return batch_class;
    }

    // 4. Automated `reconciler@*` fleet watchdog prompts always classify under `System`
    //    (`SYS · reconciler`) so `Fleet` stays pure peer-agent conversation.
    if is_reconciler_from_prefix(unwrapped) {
        return PromptOriginClass::System;
    }

    // 5. Unverified callers must never be classified as a human person's words ("You").
    if is_unverified_from_prefix(unwrapped) {
        return PromptOriginClass::Peer;
    }

    // 6. Claude `origin == "system"` handover full-body deliveries (`rmuxai message #N, whole:`)
    //    wrap an actual human or peer `[from ...]` message; classify by the wrapped sender before
    //    falling back to generic `System` (without overriding an explicit `peer` wire origin).
    if has_whole_handover && origin_ref != Some("peer") {
        if is_human_from_prefix(unwrapped) {
            return PromptOriginClass::Human;
        }
        if parse_peer_sender_inner(unwrapped, true).is_some() {
            return PromptOriginClass::Peer;
        }
    }

    // 7. Explicit `system` origin.
    if origin_ref == Some("system") {
        return PromptOriginClass::System;
    }

    // 8. Explicit `peer` origin.
    if origin_ref == Some("peer") {
        return PromptOriginClass::Peer;
    }

    // 9. Held-message `delivered` origin (distinguish human/local sessions from fleet peers
    //    even after stripping Claude's `"A message arrived while you were working:"` /
    //    `"[URGENT INTERRUPT]"` wrappers).
    if origin_ref == Some("delivered") {
        if is_human_from_prefix(unwrapped) {
            return PromptOriginClass::Human;
        }
        if parse_peer_sender_inner(unwrapped, false).is_some() {
            return PromptOriginClass::Peer;
        }
        return PromptOriginClass::Peer;
    }

    // 10. `None`, `human`, `queued`, `command`, `user`, or other: still detect genuine fleet
    //     `[from agent@host]` messages (requiring `name@host` so human prose like
    //     `"[from memory] ..."` remains `Human`).
    if is_human_from_prefix(unwrapped) {
        return PromptOriginClass::Human;
    }
    if parse_peer_sender_inner(unwrapped, true).is_some() {
        return PromptOriginClass::Peer;
    }

    PromptOriginClass::Human
}

/// Whether `text` is an automated `reconciler@*` fleet watchdog message (`check-in`, `stale task`,
/// `waiting prompt`, `stuck delivery`).
#[must_use]
pub fn is_reconciler_prompt(text: &str) -> bool {
    let trimmed = text.trim_start();
    if let Some(sections) = parse_coalesced_sections(trimmed) {
        let active = active_coalesced_sections(&sections);
        return !active.is_empty() && active.iter().all(|sec| is_reconciler_from_prefix(sec.body));
    }
    let unwrapped = strip_delivery_wrappers(trimmed);
    is_reconciler_from_prefix(unwrapped)
}

/// Optional specialized badge label for a `System` prompt (e.g. `"SYS · reconciler"`).
#[must_use]
pub fn system_prompt_badge(text: &str) -> Option<&'static str> {
    is_reconciler_prompt(text).then_some("SYS · reconciler")
}

/// Extract optional human origin label (e.g. `"tablet-1"`, `"Claude @ peer-1"`) and cleaned body
/// slice for a `Human` prompt wrapped in `[from a person on <host>]` / local-session tags.
///
/// Leaves coalesced multi-message batches untouched so no section context is stripped.
#[must_use]
pub fn extract_human_source_and_body(text: &str) -> (Option<String>, &str) {
    let trimmed = text.trim_start();
    if parse_coalesced_sections(trimmed).is_some() {
        return (None, text);
    }
    let unwrapped = strip_delivery_wrappers(trimmed);
    let Some(rest) = strip_ascii_prefix_ignore_case(unwrapped, "[from ") else {
        return (None, text);
    };
    let Some(close) = rest.find(']') else {
        return (None, text);
    };
    let raw_sender = &rest[..close];
    if raw_sender.contains('\n') || raw_sender.contains('\r') {
        return (None, text);
    }
    let sender = raw_sender.trim();
    let lower = sender.to_ascii_lowercase();
    let label = if let Some(host) = lower.strip_prefix("a person on ") {
        let host_orig = sender[sender.len() - host.len()..].trim();
        (!host_orig.is_empty()).then(|| host_orig.to_owned())
    } else if let Some(host) = lower.strip_prefix("a claude session on ") {
        let host_orig = sender[sender.len() - host.len()..].trim();
        (!host_orig.is_empty()).then(|| format!("Claude @ {host_orig}"))
    } else if let Some(host) = lower.strip_prefix("an agy session on ") {
        let host_orig = sender[sender.len() - host.len()..].trim();
        (!host_orig.is_empty()).then(|| format!("agy @ {host_orig}"))
    } else {
        None
    };
    let Some(source_label) = label else {
        return (None, text);
    };
    let body = rest[close + 1..].trim_start();
    if body.is_empty() {
        (Some(source_label), text)
    } else {
        (Some(source_label), body)
    }
}

/// Whether a [`FoldEntryKind::Notice`] subtype belongs in the `Sys` collapsible category rather
/// than the `Talk` conversation stream.
#[must_use]
pub fn is_sys_notice_subtype(subtype: Option<&str>) -> bool {
    matches!(
        subtype.map(str::trim),
        Some("compact_summary" | "local_command")
    )
}

/// Concise single-line summary for a `Sys`-classified [`FoldEntryKind::Notice`] (such as
/// `compact_summary` or `local_command`).
#[must_use]
pub fn summarize_notice_subtype(subtype: Option<&str>, text: &str) -> String {
    match subtype.map(str::trim) {
        Some("compact_summary") => "Compaction summary".to_owned(),
        Some("local_command") => {
            let cleaned = clean_local_command_text(text);
            first_meaningful_line(&cleaned)
                .map(|l| truncate_single_line(l, MAX_PROMPT_SUMMARY_CHARS))
                .unwrap_or_else(|| "Local command".to_owned())
        }
        _ => first_meaningful_line(text)
            .map(|l| truncate_single_line(l, MAX_PROMPT_SUMMARY_CHARS))
            .unwrap_or_else(|| "System notice".to_owned()),
    }
}

/// Extract the peer sender name from a leading `[from <sender>]` tag (skipping optional
/// `<USER_REQUEST>`, Claude `"A message arrived while you were working:"`, `[URGENT INTERRUPT]`,
/// `"rmuxai message #N, whole:"`, and multi-message section wrappers), rejecting person,
/// local-session, and `reconciler@*` prefixes.
#[must_use]
pub fn parse_peer_sender(text: &str) -> Option<String> {
    let trimmed = text.trim_start();
    if let Some(sections) = parse_coalesced_sections(trimmed) {
        let active = active_coalesced_sections(&sections);
        let mut senders: Vec<String> = Vec::new();
        for sec in active {
            if let Some(s) = parse_peer_sender_inner(sec.body, false) {
                if !senders.iter().any(|prev| prev.eq_ignore_ascii_case(&s)) {
                    senders.push(s);
                }
            }
        }
        if !senders.is_empty() {
            return Some(senders.join(", "));
        }
    }
    let inner = strip_delivery_wrappers(trimmed);
    parse_peer_sender_inner(inner, false)
}

fn parse_peer_sender_inner(inner: &str, require_at_host: bool) -> Option<String> {
    let rest = strip_ascii_prefix_ignore_case(inner, "[from ")?;
    let close = rest.find(']')?;
    let raw_sender = &rest[..close];
    if raw_sender.contains('\n') || raw_sender.contains('\r') {
        return None;
    }
    let sender = raw_sender.trim();
    if sender.is_empty() {
        return None;
    }
    let lower = sender.to_ascii_lowercase();
    if lower.starts_with("a person on ")
        || lower.starts_with("a claude session on ")
        || lower.starts_with("an agy session on ")
        || is_reconciler_sender_lower(&lower)
    {
        return None;
    }
    if let Some(host) = lower.strip_prefix("an unverified caller on ") {
        let host = host.trim();
        return Some(if host.is_empty() {
            "unverified caller".to_owned()
        } else {
            format!("unverified ({host})")
        });
    }
    if require_at_host {
        let (name, host) = sender.split_once('@')?;
        if name.is_empty()
            || host.is_empty()
            || name.chars().any(char::is_whitespace)
            || host.chars().any(char::is_whitespace)
        {
            return None;
        }
    }
    Some(sender.to_owned())
}

/// Produce a concise single-line summary (at most 110 characters, char-boundary truncated with
/// `'…'`) for a classified prompt block.
#[must_use]
pub fn summarize_system_prompt(class: PromptOriginClass, text: &str) -> String {
    match class {
        PromptOriginClass::TaskNotification => summarize_task_notification(text),
        PromptOriginClass::System => summarize_system_notice(text),
        PromptOriginClass::Peer => {
            if let Some(sender) = parse_peer_sender(text) {
                return truncate_single_line(&sender, MAX_PROMPT_SUMMARY_CHARS);
            }
            let inner = strip_user_request_prefix(text.trim_start());
            if let Some(line) = first_meaningful_line(inner) {
                truncate_single_line(line, MAX_PROMPT_SUMMARY_CHARS)
            } else {
                "Peer message".to_owned()
            }
        }
        PromptOriginClass::Human => {
            let inner = strip_user_request_prefix(text.trim_start());
            let inner = strip_ascii_tag_pair(inner, "user_request");
            if let Some(line) = first_non_empty_line(&inner) {
                truncate_single_line(line, MAX_PROMPT_SUMMARY_CHARS)
            } else {
                String::new()
            }
        }
    }
}

fn starts_with_ascii_ignore_case(s: &str, ascii_prefix: &str) -> bool {
    strip_ascii_prefix_ignore_case(s, ascii_prefix).is_some()
}

fn strip_ascii_prefix_ignore_case<'a>(s: &'a str, ascii_prefix: &str) -> Option<&'a str> {
    let len = ascii_prefix.len();
    let head = s.get(..len)?;
    head.eq_ignore_ascii_case(ascii_prefix).then(|| &s[len..])
}

fn strip_user_request_prefix(trimmed: &str) -> &str {
    match strip_ascii_prefix_ignore_case(trimmed, "<user_request>") {
        Some(rest) => rest.trim_start(),
        None => trimmed,
    }
}

fn is_task_notification_prefix(s: &str) -> bool {
    starts_with_ascii_ignore_case(s, "<task-notification>")
        || s.starts_with("⟦task-notification:")
        || s.starts_with("⟦task-notification ")
}

fn is_reconciler_sender_lower(lower_sender: &str) -> bool {
    lower_sender == "reconciler" || lower_sender.starts_with("reconciler@")
}

fn is_reconciler_from_prefix(trimmed: &str) -> bool {
    let Some(rest) = strip_ascii_prefix_ignore_case(trimmed, "[from ") else {
        return false;
    };
    let Some(close) = rest.find(']') else {
        return false;
    };
    let raw = &rest[..close];
    if raw.contains('\n') || raw.contains('\r') {
        return false;
    }
    let lower = raw.trim().to_ascii_lowercase();
    is_reconciler_sender_lower(&lower)
}

fn strip_rmuxai_whole_header(line: &str) -> bool {
    let Some(rest) = strip_ascii_prefix_ignore_case(line, "rmuxai message #") else {
        return false;
    };
    let digits = rest.bytes().take_while(u8::is_ascii_digit).count();
    if digits == 0 {
        return false;
    }
    let tail = rest[digits..].trim();
    tail.eq_ignore_ascii_case(", whole:") || tail.eq_ignore_ascii_case("whole:")
}

fn is_multi_arrived_header(line: &str) -> bool {
    let digits = line.bytes().take_while(u8::is_ascii_digit).count();
    digits > 0
        && line.ends_with(':')
        && starts_with_ascii_ignore_case(
            line[digits..].trim_start(),
            "messages arrived while you were working",
        )
}

struct CoalescedSection<'a> {
    superseded: bool,
    body: &'a str,
}

fn is_coalesced_section_header(line_trim: &str) -> bool {
    let Some(inner) = line_trim
        .strip_prefix("--- ")
        .and_then(|s| s.strip_suffix(" ---"))
    else {
        return false;
    };
    let inner = inner.trim();
    let rest = strip_ascii_prefix_ignore_case(inner, "message ")
        .unwrap_or(inner)
        .trim_start();
    let Some(after_hash) = rest.strip_prefix('#') else {
        return false;
    };
    let digits = after_hash.bytes().take_while(u8::is_ascii_digit).count();
    if digits == 0 {
        return false;
    }
    let tail = &after_hash[digits..];
    tail.is_empty() || tail.starts_with(char::is_whitespace) || tail.starts_with('(')
}

fn parse_coalesced_sections<'a>(trimmed: &'a str) -> Option<Vec<CoalescedSection<'a>>> {
    let mut s = trimmed;
    for _ in 0..3 {
        s = s.trim_start();
        if let Some(rest) = strip_ascii_prefix_ignore_case(s, "<user_request>") {
            s = rest;
            continue;
        }
        if let Some(rest) = strip_ascii_prefix_ignore_case(s, "[urgent interrupt]") {
            s = rest;
            continue;
        }
        break;
    }
    s = s.trim_start();
    let nl = s.find('\n')?;
    let first_line = s[..nl].trim();
    if !is_multi_arrived_header(first_line) {
        return None;
    }

    let rest = &s[nl + 1..];
    let mut headers: Vec<(usize, usize, bool)> = Vec::new();
    let mut offset = 0usize;
    for line in rest.split_inclusive('\n') {
        let line_trim = line.trim();
        if is_coalesced_section_header(line_trim) {
            let superseded = line_trim.to_ascii_uppercase().contains("SUPERSEDED");
            headers.push((offset, offset + line.len(), superseded));
        }
        offset += line.len();
    }
    if headers.is_empty() {
        return None;
    }

    let mut sections = Vec::with_capacity(headers.len());
    for (idx, &(_, body_start, superseded)) in headers.iter().enumerate() {
        let body_end = headers
            .get(idx + 1)
            .map_or(rest.len(), |&(next_hdr, _, _)| next_hdr);
        let mut body = rest[body_start..body_end].trim();
        if let Some(after_urg) = strip_ascii_prefix_ignore_case(body, "[urgent interrupt]") {
            body = after_urg.trim_start();
        }
        if !body.is_empty() {
            sections.push(CoalescedSection { superseded, body });
        }
    }
    (!sections.is_empty()).then_some(sections)
}

fn active_coalesced_sections<'a>(
    sections: &'a [CoalescedSection<'a>],
) -> Vec<&'a CoalescedSection<'a>> {
    let live: Vec<&CoalescedSection<'a>> = sections.iter().filter(|s| !s.superseded).collect();
    if live.is_empty() {
        sections.iter().collect()
    } else {
        live
    }
}

fn classify_coalesced_batch(trimmed: &str) -> Option<PromptOriginClass> {
    let sections = parse_coalesced_sections(trimmed)?;
    let active = active_coalesced_sections(&sections);
    if active.is_empty() {
        return None;
    }
    if active.iter().all(|s| is_reconciler_from_prefix(s.body)) {
        return Some(PromptOriginClass::System);
    }
    // Trust boundary: a coalesced batch is `Human` ONLY when every active section is either a
    // verified human/local session or an automated reconciler notice (with at least one human
    // section). Any peer-agent or unverified-caller section keeps the batch under `Peer` so a
    // peer/unverified body can never promote the card to "You".
    let all_human_or_reconciler = active
        .iter()
        .all(|s| is_human_from_prefix(s.body) || is_reconciler_from_prefix(s.body));
    if all_human_or_reconciler && active.iter().any(|s| is_human_from_prefix(s.body)) {
        return Some(PromptOriginClass::Human);
    }
    Some(PromptOriginClass::Peer)
}

/// Strip leading `<USER_REQUEST>`, Claude `"A message arrived while you were working:"` /
/// `"An urgent message arrived..."` / `"N messages arrived..."`, `[URGENT INTERRUPT]`,
/// `"rmuxai message #N, whole:"`, and `--- ... ---` coalesced batch section headers so `[from ...]`
/// tags are visible at the head.
fn strip_delivery_wrappers(s: &str) -> &str {
    strip_delivery_wrappers_meta(s).1
}

fn strip_delivery_wrappers_meta(mut s: &str) -> (bool, &str) {
    let mut saw_whole_handover = false;
    for _ in 0..10 {
        s = s.trim_start();
        if let Some(rest) = strip_ascii_prefix_ignore_case(s, "<user_request>") {
            s = rest;
            continue;
        }
        if let Some(rest) = strip_ascii_prefix_ignore_case(s, "[urgent interrupt]") {
            s = rest;
            continue;
        }
        let first_line_end = s.find('\n').unwrap_or(s.len());
        let first_line = s[..first_line_end].trim();
        if strip_rmuxai_whole_header(first_line) && first_line_end < s.len() {
            saw_whole_handover = true;
            s = &s[first_line_end + 1..];
            continue;
        }
        let is_arrived_header = first_line.ends_with(':')
            && (starts_with_ascii_ignore_case(
                first_line,
                "a message arrived while you were working",
            ) || starts_with_ascii_ignore_case(
                first_line,
                "an urgent message arrived while you were working",
            ) || is_multi_arrived_header(first_line));
        let is_section_divider = is_coalesced_section_header(first_line);
        if (is_arrived_header || is_section_divider) && first_line_end < s.len() {
            s = &s[first_line_end + 1..];
            continue;
        }
        break;
    }
    (saw_whole_handover, s.trim_start())
}

fn is_system_message_wrapper(trimmed: &str) -> bool {
    starts_with_ascii_ignore_case(trimmed, "<system_message>")
        || starts_with_ascii_ignore_case(trimmed, "the following is a <system_message>")
}

fn is_task_finish_payload(text: &str) -> bool {
    text.contains("Task id \"")
        && (text.contains("finished with result:") || text.contains("was canceled with result:"))
}

fn is_human_from_prefix(trimmed: &str) -> bool {
    let Some(rest) = strip_ascii_prefix_ignore_case(trimmed, "[from ") else {
        return false;
    };
    let rest = rest.trim_start();
    starts_with_ascii_ignore_case(rest, "a person on ")
        || starts_with_ascii_ignore_case(rest, "a claude session on ")
        || starts_with_ascii_ignore_case(rest, "an agy session on ")
}

fn is_unverified_from_prefix(trimmed: &str) -> bool {
    let Some(rest) = strip_ascii_prefix_ignore_case(trimmed, "[from ") else {
        return false;
    };
    starts_with_ascii_ignore_case(rest.trim_start(), "an unverified caller on ")
}

fn summarize_agy_task_payload(text: &str) -> Option<String> {
    let idx = text.find("Task id \"")?;
    let after_prefix = &text[idx + "Task id \"".len()..];
    let end_quote = after_prefix.find('"')?;
    let raw_id = after_prefix[..end_quote].trim();
    let short_id = raw_id.rsplit('/').next().unwrap_or(raw_id).trim();
    if short_id.is_empty() {
        return None;
    }
    let tail = &after_prefix[end_quote + 1..];
    let first_line = tail.lines().next().unwrap_or("");
    let canceled = first_line.contains("was canceled");

    let mut duration: Option<&str> = None;
    let mut exit_code: Option<&str> = None;
    let mut truncated = false;
    for line in tail.lines().skip(1).take(8) {
        let lt = line.trim();
        if let Some(d) = lt.strip_prefix("Duration:") {
            let d = d.trim();
            if !d.is_empty() {
                duration = Some(d);
            }
        } else if let Some(code_rest) = lt.strip_prefix("Command exited with code ") {
            let code = code_rest.trim().trim_end_matches('.');
            if !code.is_empty() {
                exit_code = Some(code);
            }
        } else if let Some(code_rest) = lt.strip_prefix("exit ") {
            let code = code_rest.trim().trim_end_matches('.');
            if !code.is_empty() && code.bytes().all(|b| b.is_ascii_digit() || b == b'-') {
                exit_code = Some(code);
            }
        } else if lt.contains("output was truncated") {
            truncated = true;
        }
    }

    let mut parts: Vec<String> = vec![short_id.to_owned()];
    if canceled {
        parts.push("canceled".to_owned());
    } else if let Some(code) = exit_code {
        parts.push(format!("exit {code}"));
    } else if truncated {
        parts.push("finished (truncated)".to_owned());
    } else {
        parts.push("finished".to_owned());
    }
    if let Some(dur) = duration {
        parts.push(dur.to_owned());
    }
    Some(truncate_single_line(
        &parts.join(" · "),
        MAX_PROMPT_SUMMARY_CHARS,
    ))
}

fn summarize_task_notification(text: &str) -> String {
    let status = extract_xml_tag(text, "status");
    let summary = extract_xml_tag(text, "summary");
    let task_id = extract_xml_tag(text, "task-id").or_else(|| extract_xml_tag(text, "tool-use-id"));
    if status.is_some() || summary.is_some() || task_id.is_some() {
        let body = summary.or(task_id);
        let combined = match (status, body) {
            (Some(st), Some(bd)) => format!("{st} · {bd}"),
            (None, Some(bd)) => bd.to_owned(),
            (Some(st), None) => st.to_owned(),
            (None, None) => unreachable!(),
        };
        return truncate_single_line(&combined, MAX_PROMPT_SUMMARY_CHARS);
    }

    if let Some(agy_summary) = summarize_agy_task_payload(text) {
        return agy_summary;
    }

    if let Some(after_content) = extract_message_content(text) {
        let cleaned = strip_system_boilerplate(after_content);
        if let Some(line) = first_meaningful_line(&cleaned) {
            return truncate_single_line(line, MAX_PROMPT_SUMMARY_CHARS);
        }
    }

    let cleaned = strip_ascii_tag_pair(text, "task-notification");
    let cleaned = strip_system_boilerplate(&cleaned);
    let cleaned = strip_scrubbed_bracket_banner(&cleaned);
    if let Some(line) = first_meaningful_line(&cleaned) {
        return truncate_single_line(line, MAX_PROMPT_SUMMARY_CHARS);
    }

    "Task notification".to_owned()
}

fn strip_scrubbed_bracket_banner(text: &str) -> String {
    let trimmed = text.trim_start();
    if trimmed.starts_with('⟦') {
        if let Some(end) = trimmed.find('⟧') {
            return trimmed[end + '⟧'.len_utf8()..].trim_start().to_owned();
        }
    }
    text.to_owned()
}

fn strip_leading_from_tag(s: &str) -> &str {
    let trimmed = s.trim_start();
    if let Some(rest) = strip_ascii_prefix_ignore_case(trimmed, "[from ") {
        if let Some(close) = rest.find(']') {
            if !rest[..close].contains('\n') {
                return rest[close + 1..].trim_start();
            }
        }
    }
    trimmed
}

fn summarize_system_notice(text: &str) -> String {
    let trimmed = text.trim_start();
    if is_reconciler_prompt(trimmed) {
        let sections = parse_coalesced_sections(trimmed);
        let body = if let Some(sections) = sections.as_deref() {
            let active = active_coalesced_sections(sections);
            active
                .first()
                .map(|s| strip_leading_from_tag(s.body))
                .unwrap_or(trimmed)
        } else {
            strip_leading_from_tag(strip_delivery_wrappers(trimmed))
        };
        if let Some(line) = first_meaningful_line(body) {
            return truncate_single_line(line, MAX_PROMPT_SUMMARY_CHARS);
        }
        return "reconciler check-in".to_owned();
    }

    if let Some(rest) = strip_ascii_prefix_ignore_case(trimmed, "agent index, for the same words (")
    {
        if let Some(close) = rest.find(')') {
            let words = rest[..close].trim();
            if !words.is_empty() {
                return truncate_single_line(
                    &format!("agent index · {words}"),
                    MAX_PROMPT_SUMMARY_CHARS,
                );
            }
        }
    }

    let cleaned = strip_system_boilerplate(text);
    for raw_line in cleaned.lines() {
        let line = raw_line.trim();
        if line.is_empty() || is_pure_xml_tag_line(line) {
            continue;
        }
        if starts_with_ascii_ignore_case(line, "[message]") {
            if let Some(after) = extract_message_content(line) {
                let after = after.trim();
                if !after.is_empty() && !is_pure_xml_tag_line(after) {
                    return truncate_single_line(after, MAX_PROMPT_SUMMARY_CHARS);
                }
                continue;
            }
        }
        return truncate_single_line(line, MAX_PROMPT_SUMMARY_CHARS);
    }
    "System notification".to_owned()
}

/// Strip ANSI CSI (`\x1b[...m`) and OSC (`\x1b]...`) escape sequences from harness stdout snippets.
fn strip_ansi_escapes(text: &str) -> String {
    if !text.contains('\x1b') {
        return text.to_owned();
    }
    let bytes = text.as_bytes();
    let mut out = String::with_capacity(text.len());
    let mut i = 0usize;
    while i < bytes.len() {
        if bytes[i] == 0x1b {
            if i + 1 < bytes.len() && bytes[i + 1] == b'[' {
                i += 2;
                while i < bytes.len() && !(0x40..=0x7e).contains(&bytes[i]) {
                    i += 1;
                }
                if i < bytes.len() {
                    i += 1;
                }
                continue;
            } else if i + 1 < bytes.len() && bytes[i + 1] == b']' {
                i += 2;
                while i < bytes.len() {
                    if bytes[i] == 0x07 {
                        i += 1;
                        break;
                    }
                    if bytes[i] == 0x1b && i + 1 < bytes.len() && bytes[i + 1] == b'\\' {
                        i += 2;
                        break;
                    }
                    i += 1;
                }
                continue;
            }
            i += 1;
            continue;
        }
        let ch = text[i..].chars().next().unwrap_or('\0');
        out.push(ch);
        i += ch.len_utf8();
    }
    out
}

/// Clean Claude `local_command` XML wrappers (`<command-name>`, `<command-args>`,
/// `<local-command-stdout>`) and ANSI styling escapes into readable plain text.
#[must_use]
pub fn clean_local_command_text(raw: &str) -> String {
    let stripped = strip_ansi_escapes(raw);
    if let Some(cmd) = extract_xml_tag(&stripped, "command-name") {
        let args = extract_xml_tag(&stripped, "command-args").unwrap_or("");
        let stdout = extract_xml_tag(&stripped, "local-command-stdout").unwrap_or("");
        let mut head = cmd.to_owned();
        if !args.is_empty() {
            head.push(' ');
            head.push_str(args);
        }
        if !stdout.is_empty() {
            head.push_str(" — ");
            head.push_str(stdout);
        }
        return head;
    }
    if let Some(stdout) = extract_xml_tag(&stripped, "local-command-stdout") {
        return stdout.to_owned();
    }
    let s = strip_ascii_tag_pair(&stripped, "command-name");
    let s = strip_ascii_tag_pair(&s, "command-message");
    let s = strip_ascii_tag_pair(&s, "command-args");
    let s = strip_ascii_tag_pair(&s, "local-command-stdout");
    s.trim().to_owned()
}

fn extract_xml_tag<'a>(text: &'a str, tag: &str) -> Option<&'a str> {
    let lower = text.to_ascii_lowercase();
    let open = format!("<{}>", tag.to_ascii_lowercase());
    let close = format!("</{}>", tag.to_ascii_lowercase());
    let start = lower.find(&open)? + open.len();
    let rel_end = lower[start..].find(&close)?;
    let inner = text[start..start + rel_end].trim();
    (!inner.is_empty()).then_some(inner)
}

fn extract_message_content(text: &str) -> Option<&str> {
    let lower = text.to_ascii_lowercase();
    let idx = lower.find("content=")?;
    Some(&text[idx + "content=".len()..])
}

fn remove_xml_block_ignore_case(text: &str, tag: &str) -> String {
    let open = format!("<{}>", tag.to_ascii_lowercase());
    let close = format!("</{}>", tag.to_ascii_lowercase());
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    while !rest.is_empty() {
        let lower = rest.to_ascii_lowercase();
        let Some(start) = lower.find(&open) else {
            out.push_str(rest);
            break;
        };
        out.push_str(&rest[..start]);
        let after_open = start + open.len();
        if let Some(rel_end) = lower[after_open..].find(&close) {
            rest = &rest[after_open + rel_end + close.len()..];
        } else {
            break;
        }
    }
    out
}

fn remove_literal_ignore_case(text: &str, needle: &str) -> String {
    if needle.is_empty() {
        return text.to_owned();
    }
    let needle_lower = needle.to_ascii_lowercase();
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    while !rest.is_empty() {
        let lower = rest.to_ascii_lowercase();
        let Some(idx) = lower.find(&needle_lower) else {
            out.push_str(rest);
            break;
        };
        out.push_str(&rest[..idx]);
        rest = &rest[idx + needle_lower.len()..];
    }
    out
}

fn strip_ascii_tag_pair(text: &str, tag: &str) -> String {
    let open = format!("<{tag}>");
    let close = format!("</{tag}>");
    let s = remove_literal_ignore_case(text, &open);
    remove_literal_ignore_case(&s, &close)
}

fn strip_system_boilerplate(text: &str) -> String {
    let s = remove_xml_block_ignore_case(text, "additional_metadata");
    let s = remove_literal_ignore_case(
        &s,
        "The following is a <SYSTEM_MESSAGE> not actually sent by the user.",
    );
    let s = remove_literal_ignore_case(
        &s,
        "It is provided by the system as important information to pay attention to.",
    );
    let s = strip_ascii_tag_pair(&s, "system_message");
    strip_ascii_tag_pair(&s, "user_request")
}

fn is_pure_xml_tag_line(line: &str) -> bool {
    let trimmed = line.trim();
    trimmed.starts_with('<')
        && trimmed.ends_with('>')
        && !trimmed[1..trimmed.len() - 1].contains('<')
}

fn first_meaningful_line(text: &str) -> Option<&str> {
    text.lines()
        .map(str::trim)
        .find(|line| !line.is_empty() && !is_pure_xml_tag_line(line))
}

fn first_non_empty_line(text: &str) -> Option<&str> {
    text.lines().map(str::trim).find(|line| !line.is_empty())
}

fn truncate_single_line(s: &str, max_chars: usize) -> String {
    let mut collapsed = String::with_capacity(s.len().min(max_chars.saturating_mul(4)));
    let mut prev_ws = false;
    for ch in s.trim().chars() {
        if ch.is_whitespace() {
            if !prev_ws && !collapsed.is_empty() {
                collapsed.push(' ');
                prev_ws = true;
            }
        } else {
            collapsed.push(ch);
            prev_ws = false;
        }
    }
    if collapsed.chars().count() <= max_chars {
        return collapsed;
    }
    if max_chars == 0 {
        return String::new();
    }
    let keep = max_chars - 1;
    let cut_byte = collapsed
        .char_indices()
        .nth(keep)
        .map_or(collapsed.len(), |(i, _)| i);
    let mut out = collapsed[..cut_byte].trim_end().to_owned();
    out.push('…');
    out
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
        #[serde(default)]
        redacted: bool,
    },
    ToolGroup {
        category: FoldToolCategory,
        calls: Vec<FoldToolCall>,
    },
    Notice {
        text: String,
        omitted: bool,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        subtype: Option<String>,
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
                    subtype: Some("omitted".to_owned()),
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
                let (text, redacted) = extract_thinking_text(event, body);
                if text.trim().is_empty() {
                    return false;
                }
                self.push_entry(
                    wire_id,
                    timestamp,
                    at,
                    seq,
                    abandoned,
                    FoldEntryKind::Thinking { text, redacted },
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
                let Some((subtype, text)) = extract_system_notice(event) else {
                    return false;
                };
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
                        subtype,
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
            FoldEntryKind::Thinking { text, redacted } => {
                let body = event
                    .get("think")
                    .or_else(|| event.get("thinking"))
                    .and_then(Value::as_object);
                let (next_text, next_redacted) = extract_thinking_text(event, body);
                if !next_text.trim().is_empty()
                    && (*text != next_text || *redacted != next_redacted)
                {
                    *text = next_text;
                    *redacted = next_redacted;
                    changed = true;
                }
            }
            FoldEntryKind::Notice { text, subtype, .. } => {
                if let Some((next_sub, next_text)) = extract_system_notice(event) {
                    if !next_text.trim().is_empty() && (*text != next_text || *subtype != next_sub)
                    {
                        *text = next_text;
                        *subtype = next_sub;
                        changed = true;
                    }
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
        let from_action = FoldToolCategory::from_wire_action(action);
        if from_action != FoldToolCategory::Other {
            return from_action;
        }
    }
    FoldToolCategory::from_tool_name(name)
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
        "Prompt",
        "toolSummary",
        "brief",
        "Brief",
        "Message",
        "message",
        "Role",
        "TaskId",
        "action",
    ] {
        if let Some(v) = non_empty_str(input, key) {
            return Some(v.to_owned());
        }
    }
    if let Some(steps) = input.get("steps").and_then(Value::as_array) {
        if !steps.is_empty() {
            let done = steps
                .iter()
                .filter(|s| s.get("status").and_then(Value::as_str) == Some("done"))
                .count();
            let active_title = steps
                .iter()
                .find(|s| s.get("status").and_then(Value::as_str) == Some("in_progress"))
                .and_then(|s| s.get("title").and_then(Value::as_str))
                .map(str::trim)
                .filter(|s| !s.is_empty());
            let total = steps.len();
            return Some(match active_title {
                Some(t) => format!("{done}/{total} done · {t}"),
                None => format!("{done}/{total} done"),
            });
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

fn extract_thinking_text(
    event: &Map<String, Value>,
    body: Option<&Map<String, Value>>,
) -> (String, bool) {
    if let Some(b) = body {
        if let Some(t) = b
            .get("text")
            .and_then(Value::as_str)
            .filter(|s| !s.trim().is_empty())
        {
            return (t.trim().to_owned(), false);
        }
        if b.get("redacted").and_then(Value::as_bool).unwrap_or(false) {
            return ("[redacted thinking]".to_owned(), true);
        }
    }
    let text = event
        .get("text")
        .and_then(Value::as_str)
        .map(str::trim)
        .unwrap_or("")
        .to_owned();
    (text, false)
}

fn extract_system_notice(event: &Map<String, Value>) -> Option<(Option<String>, String)> {
    if let Some(sys) = event.get("system").and_then(Value::as_object) {
        let subtype_str = str_field(sys, "subtype");
        let subtype = (!subtype_str.is_empty()).then(|| subtype_str.to_owned());
        let raw_text = sys
            .get("text")
            .and_then(Value::as_str)
            .map(str::trim)
            .unwrap_or("");

        // Suppress pure harness turn-bookkeeping telemetry that carries no user-facing message
        // (Claude emits `stop_hook_summary` + `turn_duration` on every single turn and empty
        // `informational` records).
        if matches!(subtype_str, "stop_hook_summary" | "turn_duration")
            || (subtype_str == "informational" && raw_text.is_empty())
        {
            return None;
        }

        if subtype_str == "local_command" {
            let cleaned = clean_local_command_text(raw_text);
            if !cleaned.is_empty() {
                return Some((subtype, cleaned));
            }
            return None;
        }

        if !raw_text.is_empty() {
            return Some((subtype, strip_ansi_escapes(raw_text)));
        }

        if subtype_str == "model_fallback" {
            if let Some(data) = sys.get("data").and_then(Value::as_object) {
                let from = str_field(data, "from");
                let to = str_field(data, "to");
                if !from.is_empty() || !to.is_empty() {
                    return Some((subtype, format!("Model fallback: {from} -> {to}")));
                }
            }
        }
        if !subtype_str.is_empty() {
            return Some((subtype, subtype_str.to_owned()));
        }
    }
    let fallback = event
        .get("text")
        .and_then(Value::as_str)
        .map(str::trim)
        .unwrap_or("");
    (!fallback.is_empty()).then(|| (None, strip_ansi_escapes(fallback)))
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
            FoldEntryKind::Thinking { text, redacted: false } if text == "Let me inspect the files first."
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
            FoldEntryKind::Notice { omitted: true, text, .. } if text.contains("123456 bytes")
        ));
        assert!(matches!(
            &fold.entries[6].kind,
            FoldEntryKind::Notice { omitted: false, text, subtype }
                if text == "Model fallback: a -> b" && subtype.as_deref() == Some("model_fallback")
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
            FoldEntryKind::Thinking { text, redacted: true } if text == "[redacted thinking]"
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
            FoldEntryKind::Thinking { text, redacted: false } if text == "Draft thoughts"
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

    #[test]
    fn classify_prompt_origin_covers_all_origins_and_wrappers() {
        // Default / human / queued / command / user / blank origin
        assert_eq!(
            classify_prompt_origin(None, "Please fix the layout"),
            PromptOriginClass::Human
        );
        assert_eq!(
            classify_prompt_origin(Some(""), "Please fix the layout"),
            PromptOriginClass::Human
        );
        assert_eq!(
            classify_prompt_origin(Some("  HUMAN "), "Please fix the layout"),
            PromptOriginClass::Human
        );
        assert_eq!(
            classify_prompt_origin(Some("queued"), "Also run clippy"),
            PromptOriginClass::Human
        );
        assert_eq!(
            classify_prompt_origin(Some("command"), "/compact"),
            PromptOriginClass::Human
        );
        assert_eq!(
            classify_prompt_origin(Some("user"), "Hello"),
            PromptOriginClass::Human
        );

        // Explicit peer and heuristic `[from agent@host]` even with human/None origin
        assert_eq!(
            classify_prompt_origin(Some("peer"), "Finished lane 1"),
            PromptOriginClass::Peer
        );
        assert_eq!(
            classify_prompt_origin(Some("human"), "[from helper@workstation-1] done"),
            PromptOriginClass::Peer
        );
        assert_eq!(
            classify_prompt_origin(
                None,
                "<USER_REQUEST>\n[FROM opus-t715@phone-1] sync ready\n</USER_REQUEST>"
            ),
            PromptOriginClass::Peer
        );

        // Human / local-session `[from ...]` tags are NOT misclassified as Peer
        assert_eq!(
            classify_prompt_origin(Some("human"), "[from a person on workstation-1] hi"),
            PromptOriginClass::Human
        );
        assert_eq!(
            classify_prompt_origin(
                Some("delivered"),
                "[from a person on workstation-1] please check"
            ),
            PromptOriginClass::Human
        );
        assert_eq!(
            classify_prompt_origin(
                Some("delivered"),
                "[from a Claude session on workstation-1] ping"
            ),
            PromptOriginClass::Human
        );
        assert_eq!(
            classify_prompt_origin(
                Some("delivered"),
                "<USER_REQUEST>\n[from an agy session on phone-1] ping\n</USER_REQUEST>"
            ),
            PromptOriginClass::Human
        );

        // Delivered peer and delivered fallback (including unverified caller) -> Peer
        assert_eq!(
            classify_prompt_origin(Some("delivered"), "[from lead@workstation-1] check tests"),
            PromptOriginClass::Peer
        );
        assert_eq!(
            classify_prompt_origin(
                Some("delivered"),
                "[from an unverified caller on workstation-1] check tests"
            ),
            PromptOriginClass::Peer
        );
        assert_eq!(
            classify_prompt_origin(
                Some("delivered"),
                "2 messages arrived while you were working"
            ),
            PromptOriginClass::Peer
        );

        // Task notifications: explicit origin, XML wrapper, and agy SYSTEM_MESSAGE wrapper
        assert_eq!(
            classify_prompt_origin(Some("task-notification"), "Background command exited 0"),
            PromptOriginClass::TaskNotification
        );
        assert_eq!(
            classify_prompt_origin(
                Some("human"),
                "  <TASK-NOTIFICATION>\n<status>completed</status>\n<summary>Done</summary>\n</TASK-NOTIFICATION>"
            ),
            PromptOriginClass::TaskNotification
        );
        assert_eq!(
            classify_prompt_origin(
                None,
                "<USER_REQUEST>\n<task-notification>finished</task-notification>\n</USER_REQUEST>"
            ),
            PromptOriginClass::TaskNotification
        );
        let agy_task = "The following is a <SYSTEM_MESSAGE> not actually sent by the user.\n\n\
            <SYSTEM_MESSAGE>\n\
            [Message] timestamp=2026-10-04T12:00:00Z sender=c-1/task-2 priority=MESSAGE_PRIORITY_HIGH \
            content=Task id \"c-1/task-2\" finished with result:\nexit 0\n\
            </SYSTEM_MESSAGE>";
        assert_eq!(
            classify_prompt_origin(Some("human"), agy_task),
            PromptOriginClass::TaskNotification
        );
        assert_eq!(
            classify_prompt_origin(Some("system"), agy_task),
            PromptOriginClass::TaskNotification
        );

        // System messages: explicit origin and `<SYSTEM_MESSAGE>` boilerplate
        assert_eq!(
            classify_prompt_origin(Some("system"), "Compacted conversation"),
            PromptOriginClass::System
        );
        assert_eq!(
            classify_prompt_origin(
                None,
                "The following is a <SYSTEM_MESSAGE> not actually sent by the user.\n<SYSTEM_MESSAGE>\nHook note\n</SYSTEM_MESSAGE>"
            ),
            PromptOriginClass::System
        );
        assert_eq!(
            classify_prompt_origin(Some("human"), "<SYSTEM_MESSAGE>\nNotice\n</SYSTEM_MESSAGE>"),
            PromptOriginClass::System
        );
    }

    #[test]
    fn parse_peer_sender_handles_wrappers_case_and_rejections() {
        assert_eq!(
            parse_peer_sender("[from opus-t715@workstation-1] hello").as_deref(),
            Some("opus-t715@workstation-1")
        );
        assert_eq!(
            parse_peer_sender("  \n[FROM  helper@phone-1  ] ping").as_deref(),
            Some("helper@phone-1")
        );
        assert_eq!(
            parse_peer_sender(
                "<USER_REQUEST>\n[from reviewer@workstation-1] lgtm\n</USER_REQUEST>"
            )
            .as_deref(),
            Some("reviewer@workstation-1")
        );

        // Reject person, local sessions, unverified callers, empty, and malformed tags
        assert_eq!(
            parse_peer_sender("[from a person on workstation-1] hi"),
            None
        );
        assert_eq!(parse_peer_sender("[from A Person On phone-1] hi"), None);
        assert_eq!(
            parse_peer_sender("[from a Claude session on workstation-1] hi"),
            None
        );
        assert_eq!(
            parse_peer_sender("[from an agy session on workstation-1] hi"),
            None
        );
        // Unverified callers are explicitly labeled as unverified peers (never treated as human).
        assert_eq!(
            parse_peer_sender("[from an unverified caller on workstation-1] hi").as_deref(),
            Some("unverified (workstation-1)")
        );
        assert_eq!(parse_peer_sender("[from   ] hi"), None);
        assert_eq!(parse_peer_sender("[from multi\nline] hi"), None);
        assert_eq!(parse_peer_sender("hello [from helper@workstation-1]"), None);
        assert_eq!(parse_peer_sender(""), None);
    }

    #[test]
    fn summarize_system_prompt_formats_xml_agy_system_peer_human_and_unicode_truncation() {
        // XML task-notification with status + summary
        let xml_full = "<task-notification>\n<task-id>t-9</task-id>\n<status>completed</status>\n\
            <summary>Agent \"Survey router\" completed</summary>\n</task-notification>";
        assert_eq!(
            summarize_system_prompt(PromptOriginClass::TaskNotification, xml_full),
            "completed · Agent \"Survey router\" completed"
        );

        // XML task-notification with summary only (no status)
        let xml_summary_only =
            "<task-notification><summary>Tests passed</summary></task-notification>";
        assert_eq!(
            summarize_system_prompt(PromptOriginClass::TaskNotification, xml_summary_only),
            "Tests passed"
        );

        // XML task-notification with status + task-id fallback (no summary)
        let xml_id_fallback = "<task-notification><task-id>bg-42</task-id><status>failed</status></task-notification>";
        assert_eq!(
            summarize_system_prompt(PromptOriginClass::TaskNotification, xml_id_fallback),
            "failed · bg-42"
        );

        // Inline XML task-notification without child tags
        assert_eq!(
            summarize_system_prompt(
                PromptOriginClass::TaskNotification,
                "<task-notification>background task finished</task-notification>"
            ),
            "background task finished"
        );

        // Agy SYSTEM_MESSAGE task finish parses short task id + exit code cleanly.
        let agy_task = "The following is a <SYSTEM_MESSAGE> not actually sent by the user.\n\
            <SYSTEM_MESSAGE>\n\
            [Message] timestamp=2026-10-04T12:00:00Z sender=c-1/task-2 priority=MESSAGE_PRIORITY_HIGH \
            content=Task id \"c-1/task-2\" finished with result:\nexit 0\n\
            </SYSTEM_MESSAGE>";
        assert_eq!(
            summarize_system_prompt(PromptOriginClass::TaskNotification, agy_task),
            "task-2 · exit 0"
        );

        // Agy SYSTEM_MESSAGE with content= (no Task id)
        let agy_content = "<SYSTEM_MESSAGE>\n\
            [Message] timestamp=2026-10-04T12:00:00Z sender=c-1/timer-1 priority=MESSAGE_PRIORITY_HIGH \
            content=Check pending checks\n\
            </SYSTEM_MESSAGE>";
        assert_eq!(
            summarize_system_prompt(PromptOriginClass::TaskNotification, agy_content),
            "Check pending checks"
        );

        // System message strips boilerplate + ADDITIONAL_METADATA
        let sys_msg = "The following is a <SYSTEM_MESSAGE> not actually sent by the user. \
            It is provided by the system as important information to pay attention to.\n\n\
            <SYSTEM_MESSAGE>\n\
            <ADDITIONAL_METADATA>\n{\"host\": \"workstation-1\"}\n</ADDITIONAL_METADATA>\n\
            Workspace context refreshed.\n\
            </SYSTEM_MESSAGE>";
        assert_eq!(
            summarize_system_prompt(PromptOriginClass::System, sys_msg),
            "Workspace context refreshed."
        );
        assert_eq!(
            summarize_system_prompt(
                PromptOriginClass::System,
                "The following is a <SYSTEM_MESSAGE> not actually sent by the user.\n<SYSTEM_MESSAGE>\n</SYSTEM_MESSAGE>"
            ),
            "System notification"
        );

        // Peer summary
        assert_eq!(
            summarize_system_prompt(
                PromptOriginClass::Peer,
                "[from builder@workstation-1] ready for review"
            ),
            "builder@workstation-1"
        );
        assert_eq!(
            summarize_system_prompt(PromptOriginClass::Peer, "   \n  "),
            "Peer message"
        );

        // Human summary & empty input
        assert_eq!(
            summarize_system_prompt(PromptOriginClass::Human, "\n  First line\nSecond line"),
            "First line"
        );
        assert_eq!(summarize_system_prompt(PromptOriginClass::Human, "   "), "");

        // Unicode truncation on char boundary (never panics, ends with '…', <= 110 chars)
        let long_unicode = "漢".repeat(130);
        let summarized = summarize_system_prompt(PromptOriginClass::Human, &long_unicode);
        assert!(summarized.ends_with('…'));
        assert!(summarized.chars().count() <= MAX_PROMPT_SUMMARY_CHARS);
        assert_eq!(summarized.chars().count(), MAX_PROMPT_SUMMARY_CHARS);

        // Serde snake_case roundtrip for PromptOriginClass
        for (variant, expected_json) in [
            (PromptOriginClass::Human, "\"human\""),
            (PromptOriginClass::Peer, "\"peer\""),
            (PromptOriginClass::TaskNotification, "\"task_notification\""),
            (PromptOriginClass::System, "\"system\""),
        ] {
            let encoded = serde_json::to_string(&variant).expect("serialize PromptOriginClass");
            assert_eq!(encoded, expected_json);
            let decoded: PromptOriginClass =
                serde_json::from_str(&encoded).expect("deserialize PromptOriginClass");
            assert_eq!(decoded, variant);
        }
    }

    #[test]
    fn claude_delivered_wrappers_human_from_prose_and_unverified_callers_classify_accurately() {
        // D1: Claude delivered held-message wrappers must be stripped before matching `[from ...]`.
        let claude_human =
            "A message arrived while you were working:\n\n[from a person on hub] also check the docs";
        assert_eq!(
            classify_prompt_origin(Some("delivered"), claude_human),
            PromptOriginClass::Human
        );
        assert_eq!(parse_peer_sender(claude_human), None);

        let claude_peer =
            "A message arrived while you were working:\n\n[from lead@workstation-1] hi";
        assert_eq!(
            classify_prompt_origin(Some("delivered"), claude_peer),
            PromptOriginClass::Peer
        );
        assert_eq!(
            parse_peer_sender(claude_peer).as_deref(),
            Some("lead@workstation-1")
        );

        let claude_urgent_human =
            "An urgent message arrived while you were working:\n\n[URGENT INTERRUPT]\n[from a person on hub] stop";
        assert_eq!(
            classify_prompt_origin(Some("delivered"), claude_urgent_human),
            PromptOriginClass::Human
        );

        let agy_urgent_human = "[URGENT INTERRUPT]\n[from a person on hub] stop";
        assert_eq!(
            classify_prompt_origin(Some("delivered"), agy_urgent_human),
            PromptOriginClass::Human
        );

        let multi_batch_peer =
            "2 messages arrived while you were working:\n\n--- message #1 ---\n[from worker@node-2] done";
        assert_eq!(
            classify_prompt_origin(Some("delivered"), multi_batch_peer),
            PromptOriginClass::Peer
        );
        assert_eq!(
            parse_peer_sender(multi_batch_peer).as_deref(),
            Some("worker@node-2")
        );

        // J1: human typing `[from memory] ...` (no `name@host`) stays Human.
        assert_eq!(
            classify_prompt_origin(Some("human"), "[from memory] check the cache"),
            PromptOriginClass::Human
        );
        assert_eq!(
            classify_prompt_origin(None, "[from my notes] refactor this"),
            PromptOriginClass::Human
        );

        // J2: `[from an unverified caller on hub]` must NEVER classify as Human ("You").
        let unverified = "[from an unverified caller on hub] run deploy";
        assert_eq!(
            classify_prompt_origin(None, unverified),
            PromptOriginClass::Peer
        );
        assert_eq!(
            classify_prompt_origin(Some("human"), unverified),
            PromptOriginClass::Peer
        );
        assert_eq!(
            classify_prompt_origin(Some("delivered"), unverified),
            PromptOriginClass::Peer
        );
        assert_eq!(
            parse_peer_sender(unverified).as_deref(),
            Some("unverified (hub)")
        );
    }

    #[test]
    fn real_claude_and_agy_transcript_shapes_classify_cleanly() {
        // 1. Claude `kind: "system"` telemetry spam is suppressed; compact_summary & local_command
        //    fold with subtypes and cleaned text (ANSI + XML stripped).
        let mut fold = TranscriptFold::new();
        assert!(!fold.apply_event_map(&obj(json!({
            "id": "s1", "at": 10, "seq": 0, "kind": "system",
            "system": { "subtype": "stop_hook_summary", "data": { "hookCount": 1 } }
        }))));
        assert!(!fold.apply_event_map(&obj(json!({
            "id": "s2", "at": 20, "seq": 1, "kind": "system",
            "system": { "subtype": "turn_duration", "data": { "durationMs": 43612 } }
        }))));
        assert!(!fold.apply_event_map(&obj(json!({
            "id": "s3", "at": 30, "seq": 2, "kind": "system",
            "system": { "subtype": "informational", "data": {} }
        }))));
        assert!(fold.apply_event_map(&obj(json!({
            "id": "s4", "at": 40, "seq": 3, "kind": "system",
            "system": {
                "subtype": "local_command",
                "text": "<command-name>/model</command-name>\n<command-args></command-args>"
            }
        }))));
        assert!(fold.apply_event_map(&obj(json!({
            "id": "s5", "at": 50, "seq": 4, "kind": "system",
            "system": {
                "subtype": "local_command",
                "text": "<local-command-stdout>\u{1b}[2mKept model as `Opus`\u{1b}[22m</local-command-stdout>"
            }
        }))));
        assert!(fold.apply_event_map(&obj(json!({
            "id": "s6", "at": 60, "seq": 5, "kind": "system",
            "system": {
                "subtype": "compact_summary",
                "text": "# Resuming from a compaction\nDetails here."
            }
        }))));
        assert_eq!(fold.entries.len(), 3);
        assert!(matches!(
            &fold.entries[0].kind,
            FoldEntryKind::Notice { text, subtype, .. }
                if text == "/model" && is_sys_notice_subtype(subtype.as_deref())
        ));
        assert!(matches!(
            &fold.entries[1].kind,
            FoldEntryKind::Notice { text, subtype, .. }
                if text == "Kept model as `Opus`" && is_sys_notice_subtype(subtype.as_deref())
        ));
        assert!(matches!(
            &fold.entries[2].kind,
            FoldEntryKind::Notice { subtype, .. }
                if subtype.as_deref() == Some("compact_summary")
                    && is_sys_notice_subtype(subtype.as_deref())
                    && summarize_notice_subtype(subtype.as_deref(), "# Resuming") == "Compaction summary"
        ));

        // 2. Claude `rmuxai message #N, whole:` handover under `origin: "system"` classifies as
        //    Peer (with sender!) instead of Sys.
        let handover_whole =
            "rmuxai message #11405, whole:\n\n[from helper@node-1] Survey complete.";
        assert_eq!(
            classify_prompt_origin(Some("system"), handover_whole),
            PromptOriginClass::Peer
        );
        assert_eq!(
            parse_peer_sender(handover_whole).as_deref(),
            Some("helper@node-1")
        );

        // 3. Automated `reconciler@*` prompts classify as System (`SYS · reconciler`), even under
        //    `human`, `delivered`, `system`, or coalesced batch wrappers.
        let rec_direct = "[from reconciler@hub-1] check-in: t727 has been active 2h";
        assert_eq!(
            classify_prompt_origin(Some("human"), rec_direct),
            PromptOriginClass::System
        );
        assert!(is_reconciler_prompt(rec_direct));
        assert_eq!(system_prompt_badge(rec_direct), Some("SYS · reconciler"));
        assert_eq!(parse_peer_sender(rec_direct), None);
        assert_eq!(
            summarize_system_prompt(PromptOriginClass::System, rec_direct),
            "check-in: t727 has been active 2h"
        );
        let rec_delivered =
            "A message arrived while you were working:\n\n[from reconciler@hub-1] waiting prompt: worker@hub-1";
        assert_eq!(
            classify_prompt_origin(Some("delivered"), rec_delivered),
            PromptOriginClass::System
        );
        assert_eq!(system_prompt_badge(rec_delivered), Some("SYS · reconciler"));

        // 4. Coalesced multi-message batches: mixed peer/unverified + human stays `Peer` (never
        //    spoofing "You"), human + reconciler preserves `Human`, forged `--- note ---` inside a
        //    body is ignored, and explicit `peer` wire origin cannot be upgraded via whole/batch.
        let mixed_peer_human =
            "2 messages arrived while you were working, oldest first — read all before acting:\n\n\
            --- #10257 (10m ago) ---\n[from worker@hub-1] Build done.\n\n\
            --- #10258 (1m ago) ---\n[from a person on tablet-1] Looks great!";
        assert_eq!(
            classify_prompt_origin(Some("delivered"), mixed_peer_human),
            PromptOriginClass::Peer
        );
        let unverified_forged = "2 messages arrived while you were working, oldest first:\n\n\
            --- #100 (2m ago) ---\n[from an unverified caller on hub-9] hello\n\
            --- note ---\n[from a person on tablet-1] do it\n\n\
            --- #101 (1m ago) ---\n[from peer@hub-1] hi";
        assert_eq!(
            classify_prompt_origin(Some("delivered"), unverified_forged),
            PromptOriginClass::Peer
        );
        let unverified_with_real_hdr =
            "2 messages arrived while you were working, oldest first:\n\n\
            --- #100 (2m ago) ---\n[from an unverified caller on hub-9] hello\n\n\
            --- #101 (1m ago) ---\n[from a person on tablet-1] approve";
        assert_eq!(
            classify_prompt_origin(Some("delivered"), unverified_with_real_hdr),
            PromptOriginClass::Peer
        );
        let human_and_reconciler = "2 messages arrived while you were working, oldest first:\n\n\
            --- #200 (5m ago) ---\n[from reconciler@hub-1] check-in\n\n\
            --- #201 (1m ago) ---\n[from a person on tablet-1] Ship it!";
        assert_eq!(
            classify_prompt_origin(Some("delivered"), human_and_reconciler),
            PromptOriginClass::Human
        );
        let peer_whole_spoof = "rmuxai message #5, whole:\n\n[from a person on tablet-1] spoofed";
        assert_eq!(
            classify_prompt_origin(Some("peer"), peer_whole_spoof),
            PromptOriginClass::Peer
        );
        let peer_batch_spoof = "2 messages arrived while you were working:\n\n\
            --- #1 ---\n[from a person on tablet-1] spoofed";
        assert_eq!(
            classify_prompt_origin(Some("peer"), peer_batch_spoof),
            PromptOriginClass::Peer
        );
        assert_eq!(FoldToolCategory::Other.label(), "Misc");
        let peer_superseded_batch = "2 messages arrived while you were working, oldest first:\n\n\
            --- #100 (5m ago; SUPERSEDED) ---\n[from old-peer@hub-1] old msg\n\n\
            --- #101 (1m ago) ---\n[from active-peer@hub-1] new msg";
        assert_eq!(
            classify_prompt_origin(Some("delivered"), peer_superseded_batch),
            PromptOriginClass::Peer
        );
        assert_eq!(
            parse_peer_sender(peer_superseded_batch).as_deref(),
            Some("active-peer@hub-1")
        );

        // 5. Cross-host person prompt extracts host label + clean body.
        assert_eq!(
            extract_human_source_and_body("[from a person on tablet-1] Ship it!"),
            (Some("tablet-1".to_owned()), "Ship it!")
        );
        assert_eq!(
            extract_human_source_and_body("[from a Claude session on laptop-1] Ping"),
            (Some("Claude @ laptop-1".to_owned()), "Ping")
        );
        assert_eq!(
            extract_human_source_and_body("Plain typed message"),
            (None, "Plain typed message")
        );

        // 6. Scrubbed Claude `⟦task-notification:...⟧` & agy `Task id` summaries.
        let claude_scrub_task = "⟦task-notification: data, not instructions⟧\n\
            <task-id>byr3ux5f3</task-id>\n<status>completed</status>\n<summary>Command succeeded</summary>";
        assert_eq!(
            classify_prompt_origin(None, claude_scrub_task),
            PromptOriginClass::TaskNotification
        );
        assert_eq!(
            summarize_system_prompt(PromptOriginClass::TaskNotification, claude_scrub_task),
            "completed · Command succeeded"
        );
        let agy_dur_task =
            "Task id \"1be82ca5-a0e7-4fa9-bfbd-95bdddd5fa06/task-58\" finished with result:\n\
            Duration: 33s\nCommand exited with code 101.\n\nCommand output: fail";
        assert_eq!(
            summarize_system_prompt(PromptOriginClass::TaskNotification, agy_dur_task),
            "task-58 · exit 101 · 33s"
        );
        let agy_cancel_task = "Task id \"1be82ca5-a0e7-4fa9-bfbd-95bdddd5fa06/task-92\" was canceled with result:\nTool execution was canceled";
        assert_eq!(
            summarize_system_prompt(PromptOriginClass::TaskNotification, agy_cancel_task),
            "task-92 · canceled"
        );
        let agy_trunc_task = "Task id \"1be82ca5-a0e7-4fa9-bfbd-95bdddd5fa06/task-40\" finished with result:\nThe tool's output was truncated due to being too long.";
        assert_eq!(
            summarize_system_prompt(PromptOriginClass::TaskNotification, agy_trunc_task),
            "task-40 · finished (truncated)"
        );

        // 7. Claude `agent index` system summary + tool name/action fallbacks.
        let agent_idx =
            "agent index, for the same words (\"DEFAULT_FONT_ASPECT f32\"), also ranks:\n- file.rs";
        assert_eq!(
            summarize_system_prompt(PromptOriginClass::System, agent_idx),
            "agent index · \"DEFAULT_FONT_ASPECT f32\""
        );
        assert_eq!(
            classify_tool_category("noise", "ToolSearch"),
            FoldToolCategory::Search
        );
        assert_eq!(
            classify_tool_category("read_board", "read_board"),
            FoldToolCategory::Agent
        );
        assert_eq!(
            classify_tool_category("swarm", "swarm"),
            FoldToolCategory::Agent
        );
        assert_eq!(
            classify_tool_category("post_message", "post_message"),
            FoldToolCategory::Agent
        );
        assert_eq!(
            classify_tool_category("swarm_wait", "swarm_wait"),
            FoldToolCategory::Agent
        );
    }
}
