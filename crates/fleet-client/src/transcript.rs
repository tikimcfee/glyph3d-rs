//! Shared fleet agent summaries, permission prompt response kinds, and transcript event parsing.
//!
//! Pure data and parsing with zero I/O or UI dependencies so every fleet client (Stage, TinyTab,
//! headless tools) projects `agent_manager_core::View` and `agent_wire::TranscriptResponse` events
//! identically.

use std::collections::HashMap;

use agent_manager_core::View;
use agent_wire::{RESPONSE_APPROVE, RESPONSE_APPROVE_ALWAYS, RESPONSE_DENY};

/// User decision answering an agent's waiting permission prompt over `OP_RESPOND`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RespondKind {
    Approve,
    ApproveAlways,
    Deny,
}

impl RespondKind {
    /// Human-readable action label for buttons, status indicators, and toasts.
    #[must_use]
    pub fn label(self) -> &'static str {
        match self {
            RespondKind::Approve => "Approve",
            RespondKind::ApproveAlways => "Approve Always",
            RespondKind::Deny => "Deny",
        }
    }

    /// Canonical `agent-wire` response string for `RespondRequest::response`.
    #[must_use]
    pub fn wire_response(self) -> &'static str {
        match self {
            RespondKind::Approve => RESPONSE_APPROVE,
            RespondKind::ApproveAlways => RESPONSE_APPROVE_ALWAYS,
            RespondKind::Deny => RESPONSE_DENY,
        }
    }
}

/// Compact summary of one live agent projected from [`View`], ready for agent pickers and headers.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AgentInfo {
    pub host: String,
    pub name: String,
    pub backend: String,
    pub status: String,
    pub detail: String,
    pub tool: String,
    pub live: bool,
    /// When the agent reached its status: the id of the prompt it shows while waiting.
    pub status_at: String,
    /// Backing `g3d-termd` session on `host` (empty when unknown / detached).
    pub session: String,
    /// Backing `g3d-termd` namespace owning `session` (empty when unknown).
    pub namespace: String,
    /// Number of messages currently held by the bus for this agent.
    pub held: i64,
    pub pinned: bool,
}

impl AgentInfo {
    /// Canonical `name@host` address.
    #[must_use]
    pub fn target(&self) -> String {
        format!("{}@{}", self.name, self.host)
    }

    /// Short display label: omits `@host` when the agent runs on `primary_host`.
    #[must_use]
    pub fn short_label_for(&self, primary_host: Option<&str>) -> String {
        if primary_host == Some(self.host.as_str()) {
            self.name.clone()
        } else {
            self.target()
        }
    }

    /// Short uppercase status badge (`WORK`, `WAIT`, `IDLE`, `END`, `LIVE`).
    #[must_use]
    pub fn status_tag(&self) -> &'static str {
        if !self.live {
            return "END";
        }
        match self.status.as_str() {
            "processing" | "working" | "running" => "WORK",
            "waiting" => "WAIT",
            "idle" => "IDLE",
            "ended" => "END",
            _ => "LIVE",
        }
    }
}

/// Kind of entry in a parsed agent transcript.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum EntryKind {
    Me,
    Agent,
    Tool,
    Action,
    Request,
    System,
}

/// One normalized entry parsed from `agent_wire::TranscriptResponse::events`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ChatEntry {
    pub id: String,
    pub kind: EntryKind,
    pub header: String,
    pub body: String,
    pub ts_short: String,
}

/// Formats an RFC 3339 timestamp into local `HH:MM` (falling back to the `T` time prefix).
#[must_use]
pub fn short_time(ts: &str) -> String {
    if let Ok(parsed) = ts.parse::<jiff::Timestamp>() {
        return parsed
            .to_zoned_datetime(jiff::tz::TimeZone::system())
            .strftime("%H:%M")
            .to_string();
    }
    if let Some((_, rest)) = ts.split_once('T') {
        return rest.chars().take(5).collect();
    }
    String::new()
}

/// Returns `true` when `name` is a read/inspection or command-execution tool classified as
/// [`EntryKind::Action`] rather than a general [`EntryKind::Tool`].
#[must_use]
pub fn is_read_action_tool(name: &str) -> bool {
    let lower = name.to_ascii_lowercase();
    matches!(
        lower.as_str(),
        "read"
            | "read_file"
            | "view_file"
            | "view_file_outline"
            | "view_code_item"
            | "grep"
            | "grep_search"
            | "find_by_name"
            | "list_dir"
            | "glob"
            | "ls"
            | "bash"
            | "run_command"
            | "command_status"
            | "search_web"
            | "read_url_content"
    )
}

/// Parses raw `agent_wire::TranscriptResponse::events` JSON objects into displayable
/// [`ChatEntry`] rows, folding `"op": "update"` events into earlier entries with the same `id`.
#[must_use]
pub fn parse_transcript_events(events: &[serde_json::Value]) -> Vec<ChatEntry> {
    let mut entries: Vec<ChatEntry> = Vec::new();
    let mut by_id: HashMap<String, usize> = HashMap::new();

    for ev in events {
        let Some(obj) = ev.as_object() else { continue };
        let id = obj
            .get("id")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .to_owned();
        let kind_s = obj.get("kind").and_then(|v| v.as_str()).unwrap_or("");
        let ts_short = obj
            .get("ts")
            .and_then(|v| v.as_str())
            .map(short_time)
            .unwrap_or_default();
        let op = obj.get("op").and_then(|v| v.as_str()).unwrap_or("add");

        let Some(body_obj) = obj.get(kind_s).and_then(|v| v.as_object()) else {
            continue;
        };

        let text = body_obj
            .get("text")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .trim();
        let text_entry = |kind: EntryKind, header: &str| {
            (!text.is_empty()).then(|| {
                (
                    kind,
                    Some(header.to_owned()),
                    Some(text.to_owned()),
                    String::new(),
                )
            })
        };
        let parsed = match kind_s {
            "prompt" => text_entry(EntryKind::Me, "ME"),
            "say" => text_entry(EntryKind::Agent, "AGENT"),
            "system" => text_entry(EntryKind::System, "SYSTEM"),
            "tool" => {
                let explicit_name = body_obj
                    .get("name")
                    .and_then(|v| v.as_str())
                    .map(str::trim)
                    .filter(|s| !s.is_empty());
                let name = explicit_name.unwrap_or("tool");
                let explicit_summary = body_obj
                    .get("summary")
                    .and_then(|v| v.as_str())
                    .or_else(|| {
                        body_obj
                            .get("input")
                            .and_then(|v| v.get("command").or_else(|| v.get("path")))
                            .and_then(|v| v.as_str())
                    })
                    .map(str::trim)
                    .filter(|s| !s.is_empty());
                let res_status = body_obj
                    .get("result")
                    .and_then(|r| r.get("status"))
                    .and_then(|v| v.as_str())
                    .unwrap_or("")
                    .trim();
                let err_tag = if !res_status.is_empty() && res_status != "ok" {
                    format!("[{res_status}]")
                } else {
                    String::new()
                };
                let kind = if is_read_action_tool(name) {
                    EntryKind::Action
                } else {
                    EntryKind::Tool
                };
                Some((
                    kind,
                    explicit_name.map(|n| format!("TOOL: {n}")),
                    explicit_summary.map(str::to_owned),
                    err_tag,
                ))
            }
            "request" => {
                let explicit_summary = body_obj
                    .get("summary")
                    .and_then(|v| v.as_str())
                    .or_else(|| body_obj.get("text").and_then(|v| v.as_str()))
                    .map(str::trim)
                    .filter(|s| !s.is_empty());
                Some((
                    EntryKind::Request,
                    Some("WAITING APPROVAL".to_owned()),
                    explicit_summary.map(str::to_owned),
                    String::new(),
                ))
            }
            _ => None,
        };

        let Some((kind, explicit_header, explicit_body, err_tag)) = parsed else {
            continue;
        };

        let format_body = |base: &str, tag: &str| -> String {
            match (base.is_empty(), tag.is_empty()) {
                (false, false) => {
                    if base.ends_with(tag) {
                        base.to_owned()
                    } else {
                        format!("{base}  {tag}")
                    }
                }
                (false, true) => base.to_owned(),
                (true, false) => tag.to_owned(),
                (true, true) => String::new(),
            }
        };

        if op == "update" && !id.is_empty() {
            if let Some(&idx) = by_id.get(&id) {
                if let Some(h) = explicit_header {
                    if !h.ends_with(": ") && !h.is_empty() {
                        entries[idx].header = h;
                    }
                    if kind_s == "tool" {
                        entries[idx].kind = kind;
                    }
                }
                if let Some(b) = explicit_body {
                    entries[idx].body = format_body(&b, &err_tag);
                } else if !err_tag.is_empty() {
                    let prev = entries[idx].body.clone();
                    entries[idx].body = format_body(&prev, &err_tag);
                }
                continue;
            }
        }
        let header = explicit_header.unwrap_or_else(|| "TOOL: tool".to_owned());
        let body = match explicit_body {
            Some(b) => format_body(&b, &err_tag),
            None if kind == EntryKind::Request => "Permission prompt".to_owned(),
            None => err_tag,
        };
        let idx = entries.len();
        if !id.is_empty() {
            by_id.insert(id.clone(), idx);
        }
        entries.push(ChatEntry {
            id,
            kind,
            header,
            body,
            ts_short,
        });
    }
    entries
}

/// Returns the subset of `entries` visible under `show_tools` and `show_actions`.
#[must_use]
pub fn visible_entries(
    entries: &[ChatEntry],
    show_tools: bool,
    show_actions: bool,
) -> Vec<&ChatEntry> {
    entries
        .iter()
        .filter(|e| match e.kind {
            EntryKind::Tool => show_tools,
            EntryKind::Action => show_actions,
            _ => true,
        })
        .collect()
}

/// Returns the latest non-empty [`EntryKind::Agent`] reply in `entries`, if any.
#[must_use]
pub fn latest_agent_reply(entries: &[ChatEntry]) -> Option<&ChatEntry> {
    entries
        .iter()
        .rev()
        .find(|e| e.kind == EntryKind::Agent && !e.body.trim().is_empty())
}

/// Projects live agents from [`View`] into sorted [`AgentInfo`] rows using neutral host order.
#[must_use]
pub fn project_agents(view: &View, local_host: Option<&str>, pins: &[String]) -> Vec<AgentInfo> {
    project_agents_with(view, local_host, pins, |_| 0)
}

/// Projects live agents from [`View`] into [`AgentInfo`] rows sorted by `host_rank`.
#[must_use]
pub fn project_agents_with(
    view: &View,
    local_host: Option<&str>,
    pins: &[String],
    host_rank: impl Fn(&str) -> u8,
) -> Vec<AgentInfo> {
    let local = local_host.filter(|h| !h.is_empty());
    let mut list: Vec<AgentInfo> = view
        .hosts
        .iter()
        .filter(|hv| hv.reachable || local.is_some_and(|l| hv.host == l))
        .flat_map(|hv| {
            hv.agents
                .iter()
                .filter(|a| a.live && !a.name.trim().is_empty())
                .map(move |a| {
                    let name = a.name.trim().to_owned();
                    let target = format!("{name}@{}", hv.host);
                    AgentInfo {
                        host: hv.host.clone(),
                        name,
                        backend: a.backend.clone(),
                        status: a.status.clone(),
                        detail: a.detail.clone(),
                        tool: a.tool.clone(),
                        live: a.live,
                        status_at: a.status_at.clone(),
                        session: a.session.clone(),
                        namespace: a.namespace.clone(),
                        held: a.held,
                        pinned: pins.iter().any(|p| p == &target),
                    }
                })
        })
        .collect();
    sort_agents_with(&mut list, host_rank);
    list
}

/// Sorts agents by pinned first, then host name, then case-insensitive agent name.
pub fn sort_agents(agents: &mut [AgentInfo]) {
    sort_agents_with(agents, |_| 0);
}

/// Sorts agents by pinned first, then `host_rank`, then host name, then case-insensitive agent name.
pub fn sort_agents_with(agents: &mut [AgentInfo], host_rank: impl Fn(&str) -> u8) {
    agents.sort_by(|a, b| {
        b.pinned
            .cmp(&a.pinned)
            .then_with(|| host_rank(&a.host).cmp(&host_rank(&b.host)))
            .then_with(|| a.host.cmp(&b.host))
            .then_with(|| a.name.to_lowercase().cmp(&b.name.to_lowercase()))
    });
}

#[cfg(test)]
mod tests {
    use agent_manager_core::{AgentRow, HostView};
    use serde_json::json;

    use super::*;

    #[test]
    fn parses_transcript_events_and_folds_updates() {
        let events = vec![
            json!({
                "id": "e1",
                "kind": "prompt",
                "ts": "2026-12-16T10:15:00Z",
                "prompt": { "text": "  hello agent  " }
            }),
            json!({
                "id": "e2",
                "kind": "tool",
                "ts": "2026-12-16T10:15:01Z",
                "tool": { "name": "read_file", "input": { "path": "src/lib.rs" } }
            }),
            json!({
                "id": "e2",
                "kind": "tool",
                "op": "update",
                "tool": {
                    "name": "read_file",
                    "summary": "src/lib.rs (42 lines)",
                    "result": { "status": "ok" }
                }
            }),
            json!({
                "id": "e3",
                "kind": "tool",
                "tool": {
                    "name": "edit_file",
                    "summary": "src/lib.rs",
                    "result": { "status": "error" }
                }
            }),
            json!({
                "id": "e4",
                "kind": "request",
                "request": { "summary": "Run cargo test?" }
            }),
            json!({
                "id": "e5",
                "kind": "say",
                "say": { "text": "Done!" }
            }),
            json!({
                "id": "e6",
                "kind": "system",
                "system": { "text": "Compacted context." }
            }),
            json!({
                "id": "e7",
                "kind": "say",
                "say": { "text": "   " }
            }),
        ];

        let parsed = parse_transcript_events(&events);
        assert_eq!(parsed.len(), 6);
        assert_eq!(parsed[0].kind, EntryKind::Me);
        assert_eq!(parsed[0].body, "hello agent");

        assert_eq!(parsed[1].kind, EntryKind::Action);
        assert_eq!(parsed[1].header, "TOOL: read_file");
        assert_eq!(parsed[1].body, "src/lib.rs (42 lines)");

        assert_eq!(parsed[2].kind, EntryKind::Tool);
        assert_eq!(parsed[2].body, "src/lib.rs  [error]");

        assert_eq!(parsed[3].kind, EntryKind::Request);
        assert_eq!(parsed[3].header, "WAITING APPROVAL");
        assert_eq!(parsed[3].body, "Run cargo test?");

        assert_eq!(parsed[4].kind, EntryKind::Agent);
        assert_eq!(parsed[4].body, "Done!");

        assert_eq!(parsed[5].kind, EntryKind::System);

        assert_eq!(visible_entries(&parsed, false, false).len(), 4);
        assert_eq!(visible_entries(&parsed, true, false).len(), 5);
        assert_eq!(visible_entries(&parsed, true, true).len(), 6);
        assert_eq!(
            latest_agent_reply(&parsed).map(|e| e.body.as_str()),
            Some("Done!")
        );
    }

    #[test]
    fn projects_and_sorts_live_agents_with_pins_and_host_rank() {
        let mk = |name: &str, live: bool, status: &str, ns: &str, sess: &str, held: i64| AgentRow {
            name: name.to_owned(),
            live,
            status: status.to_owned(),
            namespace: ns.to_owned(),
            session: sess.to_owned(),
            held,
            ..AgentRow::default()
        };
        let view = View {
            host: "node-b".to_owned(),
            hosts: vec![
                HostView {
                    host: "node-a".to_owned(),
                    reachable: true,
                    agents: vec![
                        mk("zeta", true, "idle", "agents", "zeta-sess", 0),
                        mk("dead", false, "ended", "agents", "dead-sess", 0),
                    ],
                    ..HostView::default()
                },
                HostView {
                    host: "node-b".to_owned(),
                    reachable: false,
                    agents: vec![mk("alpha", true, "processing", "agents", "alpha-sess", 2)],
                    ..HostView::default()
                },
                HostView {
                    host: "node-c".to_owned(),
                    reachable: false,
                    agents: vec![mk("offline-peer", true, "idle", "agents", "off-sess", 1)],
                    ..HostView::default()
                },
            ],
            ..View::default()
        };

        let pins = vec!["zeta@node-a".to_owned()];
        let projected = project_agents_with(&view, Some("node-b"), &pins, |h| match h {
            "node-b" => 0,
            _ => 1,
        });
        assert_eq!(projected.len(), 2);
        assert_eq!(projected[0].target(), "zeta@node-a");
        assert!(projected[0].pinned);
        assert_eq!(projected[0].status_tag(), "IDLE");
        assert_eq!(projected[0].namespace, "agents");
        assert_eq!(projected[0].session, "zeta-sess");
        assert_eq!(projected[0].held, 0);
        assert_eq!(projected[0].short_label_for(Some("node-a")), "zeta");
        assert_eq!(projected[0].short_label_for(Some("node-b")), "zeta@node-a");
        assert_eq!(projected[1].target(), "alpha@node-b");
        assert_eq!(projected[1].status_tag(), "WORK");
        assert_eq!(projected[1].namespace, "agents");
        assert_eq!(projected[1].session, "alpha-sess");
        assert_eq!(projected[1].held, 2);
    }

    #[test]
    fn respond_kind_maps_labels_and_wire_tokens() {
        assert_eq!(RespondKind::Approve.label(), "Approve");
        assert_eq!(RespondKind::Approve.wire_response(), RESPONSE_APPROVE);
        assert_eq!(
            RespondKind::ApproveAlways.wire_response(),
            RESPONSE_APPROVE_ALWAYS
        );
        assert_eq!(RespondKind::Deny.wire_response(), RESPONSE_DENY);
    }

    #[test]
    fn partial_updates_preserve_existing_tool_and_request_fields() {
        let events = vec![
            json!({
                "id": "t1",
                "kind": "tool",
                "tool": { "name": "read_file", "input": { "path": "Cargo.toml" } }
            }),
            // Status-only update without name or summary must preserve header & summary.
            json!({
                "id": "t1",
                "kind": "tool",
                "op": "update",
                "tool": { "result": { "status": "error" } }
            }),
            // Updating tool name from Action -> Tool refreshes EntryKind too.
            json!({
                "id": "t2",
                "kind": "tool",
                "tool": { "name": "read_file", "summary": "a.rs" }
            }),
            json!({
                "id": "t2",
                "kind": "tool",
                "op": "update",
                "tool": { "name": "write_file" }
            }),
            // Request update without summary/text must not clobber the prompt with fallback text.
            json!({
                "id": "r1",
                "kind": "request",
                "request": { "summary": "Allow git push?" }
            }),
            json!({
                "id": "r1",
                "kind": "request",
                "op": "update",
                "request": {}
            }),
        ];

        let parsed = parse_transcript_events(&events);
        assert_eq!(parsed.len(), 3);
        assert_eq!(parsed[0].header, "TOOL: read_file");
        assert_eq!(parsed[0].body, "Cargo.toml  [error]");
        assert_eq!(parsed[0].kind, EntryKind::Action);

        assert_eq!(parsed[1].header, "TOOL: write_file");
        assert_eq!(parsed[1].kind, EntryKind::Tool);
        assert_eq!(parsed[1].body, "a.rs");

        assert_eq!(parsed[2].body, "Allow git push?");

        assert_eq!(short_time("2026-12-16T09:42:00"), "09:42");
        assert_eq!(short_time("not-a-timestamp"), "");
    }
}
