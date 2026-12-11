//! All `wall.*` command-bus verbs, their argument validation, reply formatting,
//! and the single [`WallApi`] trait they drive.
//!
//! Ports `wall/wallCommands.js` onto [`crate::router::CommandRouter`], together
//! with the small pure helpers it imports from `WebSocketBridge.js`
//! (`normalizeRelayHost`, `parseRelayEndpoint`, `parseRelayTokenInput`) and
//! `WallBus.js` (`busStatus`, `busAttachable`, and the JS wall's screen id), plus a private
//! knob-schema helper standing in while `config.rs` and `settings.rs` are still
//! unbuilt stubs.

use std::collections::{BTreeMap, BTreeSet};

use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

use crate::conn::PanelConnState;
use crate::geom::Point;
use crate::router::{is_token_chars, CommandReply, CommandRouter, RegisterMeta};
use crate::sidebar::SidebarMode;

/// Validated settings section ids ([`crate::settings::SECTIONS`], in its order).
pub const SETTINGS_SECTION_IDS: &[&str] = &[
    "terminals",
    "text",
    "canvas",
    "groups",
    "fullscreen",
    "selection",
    "input",
    "agent",
    "status",
];

const AGENT_SIDES: &[&str] = &["right", "left", "top", "bottom"];
const AGENT_MODES: &[&str] = &[
    "toggle", "open", "close", "on", "off", "right", "left", "top", "bottom",
];

fn fmt_num(n: f64) -> String {
    if n == 0.0 {
        "0".to_string()
    } else {
        n.to_string()
    }
}

/// JavaScript `Math.round`: ties round toward `+∞`, and `-0.0` normalizes to `0.0`.
fn js_round(x: f64) -> f64 {
    let r = (x + 0.5).floor();
    if r == 0.0 {
        0.0
    } else {
        r
    }
}

fn num_arg(raw: Option<&String>, what: &str) -> Result<f64, String> {
    let Some(s) = raw else {
        return Err(format!("{what} takes a number, not 'undefined'"));
    };
    let trimmed = s.trim();
    let n: f64 = if trimmed.is_empty() {
        0.0
    } else {
        trimmed
            .parse()
            .map_err(|_| format!("{what} takes a number, not '{s}'"))?
    };
    if !n.is_finite() {
        return Err(format!("{what} takes a number, not '{s}'"));
    }
    Ok(n)
}

// ── Relay URL / `#token=` helpers (`WebSocketBridge.js`) ─────────────────────

/// Normalize a relay hostname (`normalizeRelayHost` in `WebSocketBridge.js`):
/// trim, lowercase, strip one pair of outer `[` `]` brackets, defaulting to `"localhost"`.
pub fn normalize_relay_host(host: Option<&str>) -> String {
    let mut h = host.unwrap_or("").trim().to_lowercase();
    if h.starts_with('[') && h.ends_with(']') && h.len() >= 2 {
        h = h[1..h.len() - 1].trim().to_string();
    }
    if h.is_empty() {
        "localhost".to_string()
    } else {
        h
    }
}

fn percent_decode_lossy(raw: &str) -> String {
    let bytes = raw.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'+' {
            out.push(b' ');
            i += 1;
        } else if bytes[i] == b'%' && i + 2 < bytes.len() {
            if let (Some(hi), Some(lo)) = (
                (bytes[i + 1] as char).to_digit(16),
                (bytes[i + 2] as char).to_digit(16),
            ) {
                out.push(((hi << 4) | lo) as u8);
                i += 3;
                continue;
            }
            out.push(bytes[i]);
            i += 1;
        } else {
            out.push(bytes[i]);
            i += 1;
        }
    }
    String::from_utf8(out).unwrap_or_else(|_| raw.replace('+', " "))
}

fn has_query_token_param(raw: &str) -> bool {
    let before_hash = raw.split('#').next().unwrap_or(raw);
    let Some(q_idx) = before_hash.find('?') else {
        return false;
    };
    let query = &before_hash[q_idx + 1..];
    for part in query.split(['&', ';']) {
        if part.is_empty() {
            continue;
        }
        let raw_key = part.split('=').next().unwrap_or(part);
        let decoded = percent_decode_lossy(raw_key);
        if decoded.trim().eq_ignore_ascii_case("token") {
            return true;
        }
    }
    false
}

fn search_params_get(query: &str, want_key: &str) -> Option<String> {
    let q = query.strip_prefix('?').unwrap_or(query);
    for part in q.split('&') {
        if part.is_empty() {
            continue;
        }
        let (k, v) = match part.split_once('=') {
            Some((k, v)) => (k, v),
            None => (part, ""),
        };
        if percent_decode_lossy(k) == want_key {
            return Some(percent_decode_lossy(v));
        }
    }
    None
}

fn search_params_has(query: &str, want_key: &str) -> bool {
    search_params_get(query, want_key).is_some()
}

/// Extract a capability token from a raw RFC 7230 token or `#token=<tok>` fragment/URL,
/// rejecting `?token=` query leaks and tokenless URLs (`parseRelayTokenInput`).
pub fn parse_relay_token_input(input: &str) -> Option<String> {
    let trimmed = input.trim();
    if trimmed.is_empty() || has_query_token_param(trimmed) {
        return None;
    }
    let candidate = if let Some((_, frag)) = trimmed.split_once('#') {
        search_params_get(frag, "token").unwrap_or_default()
    } else if trimmed.starts_with("token=") {
        search_params_get(trimmed, "token").unwrap_or_default()
    } else if trimmed.contains("://") {
        return None;
    } else {
        trimmed.to_string()
    };
    let tok = candidate.trim();
    if is_token_chars(tok) {
        Some(tok.to_string())
    } else {
        None
    }
}

/// Canonicalized relay endpoint returned by [`parse_relay_endpoint`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ParsedRelayEndpoint {
    pub host: String,
    pub port: u16,
    pub ws_url: String,
    pub token: Option<String>,
    pub had_hash_token: bool,
}

/// Parse a bare port or `ws`/`wss`/`http`/`https` relay URL (`parseRelayEndpoint` in
/// `WebSocketBridge.js`), never echoing secrets in error strings.
pub fn parse_relay_endpoint(
    input: &str,
    default_host: Option<&str>,
    default_https: bool,
) -> Result<ParsedRelayEndpoint, String> {
    let raw = input.trim();
    if raw.is_empty() {
        return Err("empty relay endpoint".into());
    }

    if raw.bytes().all(|b| b.is_ascii_digit()) {
        let port: u16 = raw
            .parse::<u16>()
            .ok()
            .filter(|&p| p >= 1)
            .ok_or_else(|| "invalid relay port (must be 1..65535)".to_string())?;
        let host = normalize_relay_host(default_host);
        let proto = if default_https { "wss:" } else { "ws:" };
        let url_host = if host.contains(':') {
            format!("[{host}]")
        } else {
            host.clone()
        };
        return Ok(ParsedRelayEndpoint {
            host,
            port,
            ws_url: format!("{proto}//{url_host}:{port}"),
            token: None,
            had_hash_token: false,
        });
    }

    let (before_hash, frag_opt) = match raw.split_once('#') {
        Some((b, f)) => (b, Some(f)),
        None => (raw, None),
    };
    let Some((scheme_raw, after_scheme)) = before_hash.split_once("://") else {
        return Err("invalid relay endpoint (expected port or ws/wss/http/https URL)".into());
    };
    let scheme = scheme_raw.to_lowercase();
    if !matches!(scheme.as_str(), "ws" | "wss" | "http" | "https") {
        return Err("unsupported relay URL scheme (expected ws, wss, http, or https)".into());
    }

    let (authority_and_path, query) = match after_scheme.split_once('?') {
        Some((ap, q)) => (ap, q),
        None => (after_scheme, ""),
    };
    let (authority, path) = match authority_and_path.find('/') {
        Some(idx) => (&authority_and_path[..idx], &authority_and_path[idx..]),
        None => (authority_and_path, "/"),
    };
    if authority.is_empty() {
        return Err("missing host in relay URL".into());
    }

    let (raw_host, explicit_port): (&str, Option<&str>) = if let Some(rest) =
        authority.strip_prefix('[')
    {
        let Some(close_idx) = rest.find(']') else {
            return Err("invalid relay endpoint (expected port or ws/wss/http/https URL)".into());
        };
        let ipv6 = &authority[..=close_idx + 1];
        let after_bracket = &rest[close_idx + 1..];
        if after_bracket.is_empty() {
            (ipv6, None)
        } else if let Some(p) = after_bracket.strip_prefix(':') {
            (ipv6, Some(p))
        } else {
            return Err("invalid relay endpoint (expected port or ws/wss/http/https URL)".into());
        }
    } else if let Some((h, p)) = authority.rsplit_once(':') {
        if h.contains(':') {
            return Err("invalid relay endpoint (expected port or ws/wss/http/https URL)".into());
        }
        (h, Some(p))
    } else {
        (authority, None)
    };

    if raw_host.is_empty() {
        return Err("missing host in relay URL".into());
    }
    let parsed_explicit_port: Option<u16> = match explicit_port {
        Some("") | None => None,
        Some(p) => {
            if !p.bytes().all(|b| b.is_ascii_digit()) {
                return Err("invalid port in relay URL".into());
            }
            let n = p
                .parse::<u16>()
                .ok()
                .filter(|&n| n >= 1)
                .ok_or_else(|| "invalid port in relay URL".to_string())?;
            Some(n)
        }
    };

    if has_query_token_param(raw) {
        return Err("relay token must not be passed in URL query string".into());
    }

    let mut token = None;
    let mut had_hash_token = false;
    if let Some(frag) = frag_opt {
        if search_params_has(frag, "token") {
            had_hash_token = true;
            let tok = search_params_get(frag, "token").unwrap_or_default();
            let tok_trimmed = tok.trim();
            if !is_token_chars(tok_trimmed) {
                return Err("invalid #token= in URL".into());
            }
            token = Some(tok_trimmed.to_string());
        }
    }

    let secure = scheme == "wss" || scheme == "https";
    let host = normalize_relay_host(Some(raw_host));
    let url_host = if host.contains(':') {
        format!("[{host}]")
    } else {
        host.clone()
    };

    if (scheme == "http" || scheme == "https") && search_params_has(query, "relay") {
        let relay_raw = search_params_get(query, "relay").unwrap_or_default();
        let trimmed_relay = relay_raw.trim();
        let port =
            if !trimmed_relay.is_empty() && trimmed_relay.bytes().all(|b| b.is_ascii_digit()) {
                trimmed_relay.parse::<u16>().ok().filter(|&p| p >= 1)
            } else {
                None
            }
            .ok_or_else(|| "invalid ?relay= port in URL".to_string())?;
        return Ok(ParsedRelayEndpoint {
            host,
            port,
            ws_url: format!("{}//{url_host}:{port}", if secure { "wss:" } else { "ws:" }),
            token,
            had_hash_token,
        });
    }

    let port = parsed_explicit_port.unwrap_or(if secure { 443 } else { 80 });
    let ws_path = if (scheme == "ws" || scheme == "wss") && !path.is_empty() && path != "/" {
        path
    } else {
        ""
    };
    let port_part = match parsed_explicit_port {
        Some(p) => format!(":{p}"),
        None => String::new(),
    };
    let ws_url = format!(
        "{}//{url_host}{port_part}{ws_path}",
        if secure { "wss:" } else { "ws:" }
    );
    Ok(ParsedRelayEndpoint {
        host,
        port,
        ws_url,
        token,
        had_hash_token,
    })
}

// ── Pure `WallBus.js` helpers used by `wall.bus` ─────────────────────────────

fn bus_status_word(status: Option<&str>) -> &'static str {
    match status {
        Some("waiting") => "waiting",
        Some("error") => "error",
        Some("processing") => "processing",
        Some("idle") => "idle",
        Some("ended") => "ended",
        _ => "unknown",
    }
}

/// Whether a listed rmuxai agent has a live session to attach to (`busAttachable` in `WallBus.js`).
pub fn bus_attachable(attached: Option<bool>) -> bool {
    attached != Some(false)
}

/// Display terminal id for a local rmuxai agent's direct `termd` subscription
/// (`gx-<sanitized>`, matching the JS wall's screen id in `WallBus.js`).
pub fn agent_screen_id(name: &str) -> String {
    let cleaned: String = name
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-') {
                c
            } else {
                '_'
            }
        })
        .take(61)
        .collect();
    format!("gx-{cleaned}")
}

// ── Knob schema helpers backed by `config.rs` and `settings.rs` ──────────────

fn knob_value_to_json(val: crate::settings::KnobValue) -> Value {
    match val {
        crate::settings::KnobValue::Bool(b) => Value::Bool(b),
        crate::settings::KnobValue::Number(n) => json!(n),
        crate::settings::KnobValue::Text(s) => Value::String(s),
    }
}

/// Validate a knob value against the full wall knob schema (`config::check_config`).
pub fn check_fallback_knob(key: &str, raw: &str) -> Result<Value, String> {
    crate::config::check_config(key, raw).map(knob_value_to_json)
}

/// Default value of a knob from the wall configuration schema (`config::default_knob_value`).
pub fn default_fallback_knob(key: &str) -> Result<Value, String> {
    crate::config::default_knob_value(key)
        .map(knob_value_to_json)
        .ok_or_else(|| format!("unknown wall knob '{key}'"))
}

/// Search the wall knob schema (`settings::search_settings` for `wall.config.find`).
pub fn search_fallback_knobs(query: &str) -> Vec<ConfigSearchGroup> {
    crate::settings::search_settings(query)
        .into_iter()
        .map(|g| ConfigSearchGroup {
            section_id: g.section.id.to_string(),
            section_title: g.section.title.to_string(),
            items: g
                .items
                .into_iter()
                .map(|it| ConfigSearchItem {
                    key: it.key.to_string(),
                    label: it.def.label.to_string(),
                })
                .collect(),
        })
        .collect()
}

// ── Shared data records for `WallApi` ────────────────────────────────────────

/// Terminal summary row returned in [`WallSnapshot`] (`wall.list`).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct TerminalSummary {
    pub id: String,
    pub name: String,
    pub hidden: bool,
    pub group: Option<String>,
    /// Live termd brain generation (`> 0`) when known.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub generation: Option<u64>,
    /// Per-panel connection lifecycle state when non-default (`Live { generation > 0 }` or non-`Live`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub conn_state: Option<PanelConnState>,
}

/// Group summary row returned in [`WallSnapshot`] and group verbs.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct GroupSummary {
    pub id: String,
    pub name: String,
    /// `"tile"`, `"freeform"`, or `"split"`.
    pub layout: String,
    pub columns: usize,
    pub gap: f64,
    pub bars: Option<bool>,
    pub members: Vec<String>,
    /// The group it is nested in (`wall.group.nest`), if any.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub parent: Option<String>,
    /// The agent whose team it is (`wall.agents.teams`), if any.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub team: Option<String>,
}

/// Snapshot of terminals, groups, and selection for `wall.list`.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct WallSnapshot {
    pub terminals: Vec<TerminalSummary>,
    pub groups: Vec<GroupSummary>,
    pub selection: Vec<String>,
}

/// Current fullscreen status read by `wall.fullscreen` and `wall.fullscreen.pane`.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct FullscreenStatus {
    pub active: bool,
    /// `"single"`, `"group"`, or `""` when inactive.
    pub mode: String,
    /// Active target (`id` or `group_id`) when `active` is `true`.
    pub target: Option<String>,
    /// Solo fullscreen terminal id, if in `"single"` mode.
    pub id: Option<String>,
    /// Group fullscreen id, if in `"group"` mode.
    pub group_id: Option<String>,
    /// Remembered group to return to when unzooming single-pane fullscreen.
    pub return_group: Option<String>,
    /// Whether a column (or a lone terminal) is maximized rather than one
    /// terminal fullscreen (`wall.maximize`).
    pub maximized: bool,
    pub line_px: f64,
    /// Raw state payload included in `data.fullscreen`.
    pub state: Option<Value>,
}

/// Dockable/floatable panel state (`sidebar`, `statusWindow`, `settingsPanel`, `helpPanel`).
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct PanelPlacement {
    pub open: bool,
    /// `"left"`, `"right"`, or `"float"`.
    pub side: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub float: Option<PointPayload>,
    #[serde(default)]
    pub collapsed: Vec<String>,
    /// The sidebar's list mode, `"group"` or `"host"` (`wall.sidebar mode`).
    /// `None` for the panels that have none.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mode: Option<String>,
    /// The sizes set on it (`wall.<panel> width|size`); absent while it is
    /// at its defaults.
    #[serde(default, skip_serializing_if = "PanelSize::is_default")]
    pub size: PanelSize,
    /// The section the settings window shows (`wall.settings section`).
    /// `None` for the other panels, and until one is chosen.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub section: Option<String>,
}

impl Default for PanelPlacement {
    fn default() -> Self {
        Self {
            open: false,
            side: "float".to_string(),
            float: None,
            collapsed: Vec::new(),
            mode: None,
            size: PanelSize::default(),
            section: None,
        }
    }
}

/// JSON `{ x, y }` coordinate payload.
#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
pub struct PointPayload {
    pub x: f64,
    pub y: f64,
}

impl From<Point> for PointPayload {
    fn from(p: Point) -> Self {
        Self { x: p.x, y: p.y }
    }
}

/// Patch applied by `placePanel` (`wall.sidebar`, `wall.status`, `wall.settings`, `wall.help`).
#[derive(Clone, Debug, Default, PartialEq)]
pub struct PanelPatch {
    pub open: Option<bool>,
    pub side: Option<String>,
    pub float: Option<Point>,
    pub collapsed: Option<Vec<String>>,
    /// The sidebar's list mode, `"group"` or `"host"`.
    pub mode: Option<String>,
    /// The panel's sizes, whole (`wall.<panel> width|size`).
    pub size: Option<PanelSize>,
    /// The section the settings window shows.
    pub section: Option<String>,
}

/// Which panel a panel-placement verb operates on.
pub use crate::dock::PanelKind;
use crate::dock::{PanelLimits, PanelSize, PALETTE_LIMITS};

/// Screen-space bounding box (CSS px) returned for positioning `wall.menu`
/// (unified with [`crate::camera::ScreenBox`]).
pub use crate::camera::ScreenBox;

/// Target passed to [`WallApi::open_menu`] (`MenuTarget` in `contextMenu.js`).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "lowercase")]
pub enum MenuTarget {
    /// `part` is `"body"`, `"title"`, `"edge"`, or `"row"`: its row in the
    /// sidebar, the one part a hidden terminal has.
    Terminal {
        id: String,
        part: String,
    },
    Group {
        id: String,
    },
    Canvas,
    /// An agent's row in the sidebar, by `name` or `name@host`.
    Agent {
        target: String,
    },
}

/// Matched knob entry returned in [`ConfigSearchGroup`] (`wall.config.find`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ConfigSearchItem {
    pub key: String,
    pub label: String,
}

/// Matched section and its knobs for `wall.config.find`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ConfigSearchGroup {
    pub section_id: String,
    pub section_title: String,
    pub items: Vec<ConfigSearchItem>,
}

/// One rmuxai agent entry in [`BusHostGroup`] (`wall.bus`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BusAgentEntry {
    pub name: String,
    pub target: String,
    pub status: Option<String>,
    pub end_reason: Option<String>,
    pub detail: Option<String>,
    pub attached: Option<bool>,
}

/// Host group of live rmuxai agents (`WallBus.hosts()`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BusHostGroup {
    pub host: String,
    pub agents: Vec<BusAgentEntry>,
}

/// Bus state read by `wall.bus`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BusView {
    /// `None` when no snapshot has arrived (`reason` explains why).
    pub snapshot_host: Option<String>,
    pub reason: String,
    pub hosts: Vec<BusHostGroup>,
    /// `Some` while the feed is down: `hosts` is the fleet as it last was.
    pub stale: Option<crate::sidebar::BusStale>,
}

/// Result of [`WallApi::attach_agent`] (`wall.attach`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AttachOutcome {
    pub id: String,
    pub existing: bool,
}

/// Result of [`WallApi::agent_set_open`] (`wall.agent`).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct AgentOpenResult {
    pub open: bool,
    pub side: String,
    pub session: Option<String>,
    pub missing: Option<String>,
}

/// Result of [`WallApi::agent_set_side`] (`wall.agent.side`).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct AgentSideResult {
    pub side: String,
}

/// Result of [`WallApi::agent_set_bulk_expanded`] (`wall.agent.expand` / `collapse`).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct AgentBulkExpandResult {
    pub changed: usize,
}

/// Result of [`WallApi::agent_toggle_event`] (`wall.agent.show`).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct AgentToggleEventResult {
    #[serde(rename = "eventId")]
    pub event_id: String,
    pub expanded: bool,
}

/// Result of [`WallApi::agent_jump`] (`wall.agent.jump`).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct AgentJumpResult {
    pub live: bool,
    #[serde(rename = "eventId")]
    pub event_id: String,
    pub offset: usize,
}

/// Result of [`WallApi::agent_load_earlier`] (`wall.agent.earlier`).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct AgentEarlierResult {
    pub loaded: usize,
}

fn value_display(v: &Value) -> String {
    match v {
        Value::String(s) => s.clone(),
        Value::Bool(b) => b.to_string(),
        Value::Number(n) => n.to_string(),
        Value::Null => "null".to_string(),
        other => other.to_string(),
    }
}

// ── The single host trait (`WallApi`) ────────────────────────────────────────

/// The wall's imperative surface as `wall/wallCommands.js` calls it.
///
/// Implementing this single trait on the real wall (or a headless test double)
/// wires all 54 `wall.*` verbs with identical argument validation, error refusal
/// text, and structured replies.
/// What a history verb says on a wall that keeps none.
const NO_HISTORY: &str = "this wall keeps no layout history";

const NO_STRIPS: &str = "this wall has no strips";
const NO_DESKS: &str = "this wall has no desktops";

pub trait WallApi {
    // ── Terminals, visibility, focus & framing ───────────────────────────
    fn snapshot(&self) -> WallSnapshot;
    fn has_terminal(&self, id: &str) -> bool;
    fn is_shown(&self, id: &str) -> bool;
    fn shown_order(&self) -> Vec<String>;
    fn focused_id(&self) -> Option<String>;

    fn hide(&mut self, id: &str) -> Result<(), String>;
    fn show(&mut self, id: &str) -> Result<(), String>;

    // ── Layout history (`wall.undo`, `wall.redo`, `wall.history`) ─────────
    /// Undo the last layout step; what was undone.
    fn history_undo(&mut self) -> Result<String, String> {
        Err(NO_HISTORY.into())
    }
    /// Redo the last undone layout step.
    fn history_redo(&mut self) -> Result<String, String> {
        Err(NO_HISTORY.into())
    }
    /// The newest `n` steps, newest first, only `by`'s when given.
    fn history_log(
        &self,
        _n: usize,
        _by: Option<&str>,
    ) -> Result<Vec<crate::history::HistoryEntry>, String> {
        Err(NO_HISTORY.into())
    }
    /// Steps undo and redo can take.
    fn history_depth(&self) -> (usize, usize) {
        (0, 0)
    }
    /// Open a group: every step until [`WallApi::history_end`] is one, made by `actor`.
    fn history_begin(&mut self, _actor: crate::history::Actor) -> Result<(), String> {
        Err(NO_HISTORY.into())
    }
    /// Close the group [`WallApi::history_begin`] opened; `actor`, when given,
    /// must be the one that opened it.
    fn history_end(&mut self, _actor: Option<crate::history::Actor>) -> Result<(), String> {
        Err(NO_HISTORY.into())
    }
    /// Focus terminal `id` without moving or easing the camera (`wall.focus`).
    /// Defaults to [`Self::focus_and_frame`] for minimal test doubles.
    fn focus(&mut self, id: &str) -> Result<(), String> {
        self.focus_and_frame(id)
    }
    fn focus_and_frame(&mut self, id: &str) -> Result<(), String>;
    fn spawn(&mut self, at: Option<Point>) -> Result<String, String>;
    fn fit_all(&mut self) -> Result<(), String>;
    /// Arrange every group and loose terminal ([`crate::arrange`]), by `by` (kept as
    /// the `arrangeBy` knob) or the knob's; the camera then shows it all. Returns how
    /// many moved.
    fn arrange(&mut self, _by: Option<crate::arrange::ArrangeBy>) -> Result<usize, String> {
        Err("this wall does not arrange".into())
    }
    /// Focus and frame the `n`th group or loose terminal (from 1) in reading order;
    /// returns its id.
    fn go_to_unit(&mut self, _n: usize) -> Result<String, String> {
        Err("this wall does not count its groups".into())
    }
    /// Focus and frame the unit (group or shown terminal) named `id`; returns its id.
    fn go_to_unit_id(&mut self, _id: &str) -> Result<String, String> {
        Err("this wall does not navigate by unit id".into())
    }
    /// Focus and frame the next (`dir >= 0`) or previous (`dir < 0`) terminal whose agent
    /// is waiting on a person, in row order.
    fn attention(&mut self, _dir: i32) -> Result<Option<String>, String> {
        Err("this wall does not track waiting agents".into())
    }
    /// Center the visible viewport (beside docked UI) on world `(x, y)` at current zoom.
    fn pan_to(&mut self, _x: f64, _y: f64) -> Result<(), String> {
        Err("this wall does not pan by verb".into())
    }
    /// Enter, exit, or toggle overview mode (`toggle|on|off`); returns whether overview is now active.
    fn overview(&mut self, _mode: &str) -> Result<bool, String> {
        Err("this wall has no overview".into())
    }
    /// Cycle the focused unit's width preset (`step >= 0` next, `< 0` prev); returns
    /// `(unit_id, fraction, resized_member_count)`.
    fn cycle_column_width(&mut self, _step: i32) -> Result<(String, f64, usize), String> {
        Err("this wall does not cycle column widths".into())
    }
    /// `wall.strip.focus <left|right|up|down|first|last>`: focus along the rows; the
    /// terminal focused, if focus moved.
    fn strip_focus(&mut self, _dir: &str) -> Result<Option<String>, String> {
        Err(NO_STRIPS.into())
    }
    /// `wall.strip.move <left|right|up|down>`: move the focused unit along the rows.
    fn strip_move(&mut self, _dir: &str) -> Result<String, String> {
        Err(NO_STRIPS.into())
    }
    /// `wall.desk.enter <id>`: enter a desktop (by its id or a pane's): the camera frames
    /// its view; the desktop entered.
    fn desk_enter(&mut self, _id: &str) -> Result<String, String> {
        Err(NO_DESKS.into())
    }
    /// `wall.desk.leave`: back to the canvas.
    fn desk_leave(&mut self) -> Result<String, String> {
        Err(NO_DESKS.into())
    }
    /// Whether every terminal lives in a desktop (`wall.maximize` then enters one).
    fn desktops_on(&self) -> bool {
        false
    }
    /// The desktop entered, if any.
    fn desk_entered(&self) -> Option<String> {
        None
    }
    /// `wall.desk.focus <left|right|up|down|first|last>`: in the focused pane's desktop,
    /// the column or pane that way (the view following); past a column's end up or down,
    /// the desktop above or below; at a strip's end on the canvas, along the rows. The
    /// pane focused, if focus moved.
    fn desk_focus(&mut self, _dir: &str) -> Result<Option<String>, String> {
        Err(NO_DESKS.into())
    }
    /// `wall.desk.move <left|right|up|down>`: the focused pane's column left or right in
    /// its desktop, or the pane up or down its column; past the end up or down, to the
    /// desktop above or below; at a strip's end on the canvas, its desktop along the row.
    fn desk_move(&mut self, _dir: &str) -> Result<String, String> {
        Err(NO_DESKS.into())
    }
    /// `wall.desk.consume <left|right>`: a lone pane joins the column that way; a stacked
    /// one leaves as a column of its own.
    fn desk_consume(&mut self, _dir: &str) -> Result<String, String> {
        Err(NO_DESKS.into())
    }
    /// `wall.desk.width <next|prev>` / `wall.desk.height <next|prev|reset>`: the focused
    /// pane's column width (`columnWidths`) or pane height (`deskHeights`) presets.
    fn desk_width(&mut self, _forward: bool) -> Result<String, String> {
        Err(NO_DESKS.into())
    }
    fn desk_height(&mut self, _step: Option<bool>) -> Result<String, String> {
        Err(NO_DESKS.into())
    }
    /// `wall.desk.full [toggle|on|off]`: the focused pane's column at the view's full width.
    fn desk_full(&mut self, _on: Option<bool>) -> Result<String, String> {
        Err(NO_DESKS.into())
    }
    /// `wall.desk.display [toggle|stacked|tabbed]`: the focused pane's column stacked or
    /// tabbed.
    fn desk_display(&mut self, _tabbed: Option<bool>) -> Result<String, String> {
        Err(NO_DESKS.into())
    }
    /// `wall.desk.size <w> <h>|fit [id]` and `wall.desk.scale <f> [id]`: a desktop's own view
    /// size (`None`: fit the viewport) and its drawn scale (default: the focused one's).
    fn desk_size(
        &mut self,
        _size: Option<(f64, f64)>,
        _id: Option<&str>,
    ) -> Result<String, String> {
        Err(NO_DESKS.into())
    }
    fn desk_scale(&mut self, _scale: f64, _id: Option<&str>) -> Result<String, String> {
        Err(NO_DESKS.into())
    }
    /// `wall.desk.send <desktop> [id]`: pane `id` (default: the focused one) into another
    /// desktop as a new column.
    fn desk_send_to(&mut self, _to: &str, _id: Option<&str>) -> Result<String, String> {
        Err(NO_DESKS.into())
    }
    /// `wall.strip.consume <left|right> [id]`: terminal `id` (default: the focused
    /// one, else focused first) into the next column, or out of its own.
    fn strip_consume(&mut self, _dir: &str, _id: Option<&str>) -> Result<String, String> {
        Err(NO_STRIPS.into())
    }
    /// `wall.strip.float [on|off|toggle] [id]`: a terminal's unit (default: the
    /// focused one's) off the rows, or back.
    fn strip_float(&mut self, _mode: Option<&str>, _id: Option<&str>) -> Result<String, String> {
        Err(NO_STRIPS.into())
    }
    /// `wall.strip.sort`: each row in name order, once; how many rows changed.
    fn strip_sort(&mut self) -> Result<usize, String> {
        Err(NO_STRIPS.into())
    }
    fn close_terminal(&mut self, id: &str) -> Result<CommandReply, String>;
    fn rename_terminal(&mut self, id: &str, name: &str) -> Result<(), String>;
    fn terminal_name(&self, id: &str) -> String;

    // ── Wall selection & terminal text clipboard ─────────────────────────
    fn selection(&self) -> Vec<String>;
    fn select(&mut self, ids: &[String]) -> Result<(), String>;

    fn terminal_selection_text(&self, id: &str) -> String;
    fn selection_clipboard(&self) -> String;
    fn write_clipboard(&mut self, text: &str) -> Result<(), String>;
    fn read_clipboard(&mut self) -> Result<String, String>;
    /// Read the system clipboard synchronously (`Ok(Some(text))`), or emit an async
    /// read-clipboard request for `id` (`Ok(None)`). Defaults to [`Self::read_clipboard`].
    fn request_clipboard_paste(&mut self, _id: &str) -> Result<Option<String>, String> {
        self.read_clipboard().map(Some)
    }
    fn paste_into_terminal(&mut self, id: &str, text: &str) -> Result<bool, String>;
    fn notify(&mut self, message: &str);

    // ── Fullscreen ───────────────────────────────────────────────────────
    fn fullscreen_info(&self) -> FullscreenStatus;
    fn fullscreen_exit(&mut self) -> Result<(), String>;
    fn fullscreen_enter_default(&mut self, id: &str) -> Result<bool, String>;
    fn fullscreen_enter(&mut self, id: &str, return_group: Option<&str>) -> Result<bool, String>;
    fn fullscreen_enter_group(&mut self, gid: &str) -> Result<bool, String>;
    /// Maximize terminal `id`'s column (`id` alone when it is in none).
    fn maximize_enter(&mut self, id: &str) -> Result<bool, String>;
    fn fullscreen_text(&mut self, dir: i32) -> Result<Option<f64>, String>;

    // ── Groups, splits, panes & focus history ────────────────────────────
    fn has_group(&self, gid: &str) -> bool;
    fn group_of(&self, id: &str) -> Option<String>;
    fn group_info(&self, gid: &str) -> Result<GroupSummary, String>;
    fn group_name(&self, gid: &str) -> Result<String, String>;
    fn group_create(&mut self, ids: &[String]) -> Result<String, String>;
    fn group_add(&mut self, gid: &str, ids: &[String]) -> Result<(), String>;
    fn group_remove(&mut self, ids: &[String]) -> Result<(), String>;
    fn group_ungroup(&mut self, gid: &str) -> Result<(), String>;
    fn group_set_layout(&mut self, gid: &str, layout: &str, gap: Option<f64>)
        -> Result<(), String>;
    fn group_set_bars(&mut self, gid: &str, on: bool) -> Result<(), String>;
    fn group_set_gap(&mut self, gid: &str, gap: f64) -> Result<(), String>;
    fn group_rename(&mut self, gid: &str, name: &str) -> Result<(), String>;
    fn group_move(&mut self, gid: &str, dx: f64, dy: f64) -> Result<(), String>;
    fn frame_group(&mut self, gid: &str) -> Result<bool, String>;

    fn split_terminal(&mut self, dir: &str, id: Option<&str>) -> Result<String, String>;
    fn focus_pane(&mut self, dir: &str) -> Result<Option<String>, String>;
    fn group_move_pane(&mut self, id: &str, dir: &str) -> Result<Option<String>, String>;
    fn step_focus_history(&mut self, dir: i32) -> Result<Option<String>, String>;

    // ── Panels, palette, status & context menu ───────────────────────────
    fn panel(&self, kind: PanelKind) -> PanelPlacement;
    fn set_panel(&mut self, kind: PanelKind, patch: PanelPatch);
    /// Whether the command palette overlay is currently open (`wall.palette`).
    fn palette_open(&self) -> bool {
        false
    }
    /// Open or close the command palette overlay (`wall.palette`).
    fn set_palette_open(&mut self, _open: bool) {}

    /// The command palette's size (`wall.palette size`): its width and
    /// height, in the floating half of a [`PanelSize`].
    fn palette_size(&self) -> PanelSize {
        PanelSize::default()
    }

    /// Set the command palette's size.
    fn set_palette_size(&mut self, _size: PanelSize) {}
    fn termd_state(&self) -> String;
    fn termd_dismiss_lost(&mut self) -> bool;

    fn view_size(&self) -> (f64, f64);
    fn terminal_screen_box(&self, id: &str) -> Result<ScreenBox, String>;
    fn group_header_screen_box(&self, gid: &str) -> Result<Option<ScreenBox>, String>;
    fn open_menu(&mut self, target: MenuTarget, at: Point) -> Result<Value, String>;
    fn close_menu(&mut self);

    // ── Config knobs ─────────────────────────────────────────────────────
    fn config_entries(&self) -> Vec<(String, Value)>;
    fn config_get(&self, key: &str) -> Result<Value, String>;
    fn config_check(&self, key: &str, raw: &str) -> Result<Value, String> {
        check_fallback_knob(key, raw)
    }
    fn config_set(&mut self, key: &str, value: Value) -> Result<Value, String>;
    fn config_reset(&mut self, key: &str) -> Result<Value, String>;
    fn config_search(&self, query: &str) -> Vec<ConfigSearchGroup> {
        search_fallback_knobs(query)
    }

    // ── Live and compiled (`wall.mode`, [`crate::run_mode`]) ─────────────
    /// How the wall is running, and a switch under way.
    fn run_mode(&self) -> crate::run_mode::RunModeState {
        crate::run_mode::RunModeState::default()
    }
    /// Start a switch; on success the host is asked to start the new wall.
    fn begin_mode_switch(
        &mut self,
        _to: crate::run_mode::ModeSwitch,
        _tree: Option<&str>,
    ) -> Result<crate::run_mode::Switching, String> {
        Err("this wall cannot switch".to_string())
    }
    /// The switcher's progress, shown as a notice.
    fn report_mode_switch(&mut self, _text: &str) -> Result<crate::run_mode::ModeSwitch, String> {
        Err("no switch is under way".to_string())
    }
    /// The switch failed (`text` says why): the wall carries on as it was.
    fn fail_mode_switch(&mut self, _text: &str) -> Option<crate::run_mode::ModeSwitch> {
        None
    }

    // ── Relationships (`wall.graph`, [`crate::graph`]) ───────────────────
    /// The nodes and edges as they are now.
    fn graph_view(&self) -> crate::graph::GraphView {
        crate::graph::GraphView::default()
    }
    /// Whether the wall draws the edges.
    fn graph_shown(&self) -> bool {
        false
    }
    fn set_graph_shown(&mut self, _on: bool) -> Result<(), String> {
        Err("this wall keeps no graph".to_string())
    }
    /// Record a message: its two ends as node ids, and the edge's count.
    fn graph_message(
        &mut self,
        _from: &str,
        _to: &str,
        _text: &str,
    ) -> Result<(String, String, u32), String> {
        Err("this wall keeps no graph".to_string())
    }
    /// Draw or relabel a link: its two ends as node ids, and whether it is new.
    fn graph_link(
        &mut self,
        _from: &str,
        _to: &str,
        _label: &str,
    ) -> Result<(String, String, bool), String> {
        Err("this wall keeps no graph".to_string())
    }
    /// Remove a link; whether there was one.
    fn graph_unlink(&mut self, _from: &str, _to: &str) -> Result<bool, String> {
        Err("this wall keeps no graph".to_string())
    }
    /// Forget recorded messages and/or links; how many edges went.
    fn graph_clear(&mut self, _messages: bool, _links: bool) -> usize {
        0
    }
    /// The clips on the graph's wires, by id ([`crate::clips`]).
    fn clips(&self) -> BTreeMap<String, crate::clips::Clip> {
        BTreeMap::new()
    }
    /// Apply a clip op, saying what it did.
    fn clip_op(&mut self, _op: crate::clips::ClipOp) -> Result<String, String> {
        Err("this wall keeps no clips".to_string())
    }
    /// Make the next drag on the empty canvas draw a tie line (`wall.clip.draw`).
    fn arm_tie_line(&mut self) {}
    /// The wire between two agents or terminals, named as `wall.graph` names them.
    fn graph_pair(&self, _a: &str, _b: &str) -> Result<crate::clips::Pair, String> {
        Err("this wall keeps no graph".to_string())
    }

    /// What the host last published of the wall's focus, and how it went
    /// (`wall.focus.publish`); `None` before it has published anything.
    fn focus_publish_report(&self) -> Option<String> {
        None
    }

    // ── rmuxai bus, fleet work, Agent View & relay token ────────────────
    fn bus_view(&self) -> BusView;
    fn fleet_open(
        &mut self,
        tab: crate::fleet::FleetTab,
        selected: Option<&str>,
    ) -> crate::fleet::FleetPanelState {
        crate::fleet::FleetPanelState {
            open: true,
            tab,
            selected: selected.map(str::to_string),
        }
    }
    fn fleet_close(&mut self) -> crate::fleet::FleetPanelState {
        crate::fleet::FleetPanelState {
            open: false,
            tab: crate::fleet::FleetTab::default(),
            selected: None,
        }
    }
    fn fleet_work(&self) -> crate::fleet::FleetWork {
        crate::fleet::FleetWork::default()
    }
    fn terminals_attached_to(&self, target: &str) -> Vec<String>;

    /// Change what the shell shows (`wall.view*`).
    fn shell_cmd(&mut self, _cmd: crate::views::ShellCmd) -> Result<Value, String> {
        Err("this wall draws no shell".into())
    }

    /// Show the UI kit's gallery at `page` (`None`: hide it) (`wall.kit`).
    fn set_kit_gallery(&mut self, _page: Option<String>) -> Result<Value, String> {
        Err("this wall draws no UI kit".into())
    }
    fn attach_agent(&mut self, target: &str) -> Result<AttachOutcome, String>;

    /// Show the new-agent form in the open menu, landing the agent at `place`; `dir` is the
    /// folder of the terminal it was opened from, when the host knows it (`wall.agent.form open`).
    fn agent_form_open(
        &mut self,
        _place: crate::new_agent::AgentPlace,
        _dir: Option<String>,
    ) -> Result<Value, String> {
        Err("this wall starts no agents".into())
    }
    /// Change a field of the open form (`wall.agent.form set`).
    fn agent_form_set(
        &mut self,
        _field: crate::new_agent::FormField,
        _value: &str,
    ) -> Result<Value, String> {
        Err("no new-agent form is open".into())
    }
    /// Start the agent the open form describes (`wall.agent.form start`).
    fn agent_form_start(&mut self) -> Result<Value, String> {
        Err("no new-agent form is open".into())
    }
    /// Ask the bus to start an agent, and expect its terminal (`wall.agent.new`).
    fn agent_new(&mut self, _request: crate::new_agent::NewAgentRequest) -> Result<Value, String> {
        Err("this wall starts no agents".into())
    }

    /// [`Self::attach_agent`], and open the Agent View of the terminal it
    /// reveals or opens (`wall.attach <target> view`). This default opens
    /// the view of a terminal that is already there; a wall whose attach
    /// asks for a terminal that arrives later opens it then.
    fn attach_agent_with_view(&mut self, target: &str) -> Result<AttachOutcome, String> {
        let outcome = self.attach_agent(target)?;
        if outcome.existing {
            self.agent_set_open(&outcome.id, "open")?;
        }
        Ok(outcome)
    }

    fn agent_set_open(&mut self, id: &str, how: &str) -> Result<AgentOpenResult, String>;
    fn agent_set_side(&mut self, id: &str, side: &str) -> Result<AgentSideResult, String>;
    fn agent_set_filter(
        &mut self,
        id: &str,
        mode: &str,
        categories: &[String],
    ) -> Result<Value, String>;
    fn agent_set_bulk_expanded(
        &mut self,
        id: &str,
        expanded: bool,
        categories: &[String],
    ) -> Result<AgentBulkExpandResult, String>;
    fn agent_toggle_event(
        &mut self,
        id: &str,
        event_id: &str,
        how: &str,
    ) -> Result<AgentToggleEventResult, String>;
    fn agent_show_full_body(&mut self, id: &str, event_id: &str) -> Result<(), String>;
    fn agent_jump(&mut self, id: &str, target: &str) -> Result<AgentJumpResult, String>;
    fn agent_load_earlier(&mut self, id: &str) -> Result<AgentEarlierResult, String>;
    /// Pin/unpin terminal `id`'s Agent View scroll list to the live tail (`wall.agent.follow`).
    /// `mode` is `"tail"`, `"on"`, `"off"`, or `"toggle"`; returns the resulting `stick_bottom`.
    fn agent_set_stick_bottom(&mut self, _id: &str, mode: &str) -> Result<bool, String> {
        Ok(mode != "off")
    }

    /// Active `(host, port)` of the WebSocket relay bridge, or `None` when not running.
    fn relay_endpoint(&self) -> Option<(String, u16)>;
    fn set_relay_token(&mut self, token: &str) -> Result<(), String>;
}

// ── Shared internal helpers matching `wallCommands.js` ───────────────────────

fn terminal_ids<W: WallApi>(wall: &W, args: &[String], min: usize) -> Result<Vec<String>, String> {
    if args.len() < min {
        return Err("name a terminal".into());
    }
    for id in args {
        if !wall.has_terminal(id) {
            return Err(format!("no terminal '{id}'"));
        }
    }
    Ok(args.to_vec())
}

fn text_target<W: WallApi>(wall: &W, args: &[String]) -> Result<String, String> {
    let id = match args.first() {
        Some(named) => Some(named.clone()),
        None => wall.focused_id(),
    };
    let Some(id) = id else {
        return Err("no terminal named, and none is focused".into());
    };
    if !wall.has_terminal(&id) {
        return Err(format!("no terminal '{id}'"));
    }
    Ok(id)
}

fn place_panel<W: WallApi>(
    wall: &mut W,
    kind: PanelKind,
    name: &str,
    args: &[String],
) -> Result<(), String> {
    let what = args.first().map_or("toggle", String::as_str);
    match what {
        "toggle" => {
            let cur = wall.panel(kind);
            wall.set_panel(
                kind,
                PanelPatch {
                    open: Some(!cur.open),
                    ..PanelPatch::default()
                },
            );
            Ok(())
        }
        "open" | "close" => {
            wall.set_panel(
                kind,
                PanelPatch {
                    open: Some(what == "open"),
                    ..PanelPatch::default()
                },
            );
            Ok(())
        }
        "left" | "right" => {
            wall.set_panel(
                kind,
                PanelPatch {
                    open: Some(true),
                    side: Some(what.to_string()),
                    ..PanelPatch::default()
                },
            );
            Ok(())
        }
        "float" => {
            let float = if args.get(1).is_some() {
                Some(Point::new(
                    num_arg(args.get(1), "x")?,
                    num_arg(args.get(2), "y")?,
                ))
            } else {
                None
            };
            wall.set_panel(
                kind,
                PanelPatch {
                    open: Some(true),
                    side: Some("float".to_string()),
                    float,
                    ..PanelPatch::default()
                },
            );
            Ok(())
        }
        "width" | "size" => {
            let mut size = wall.panel(kind).size;
            size_words(&mut size, &kind.limits(), kind.name(), args)?;
            wall.set_panel(
                kind,
                PanelPatch {
                    size: Some(size),
                    ..PanelPatch::default()
                },
            );
            Ok(())
        }
        _ => Err(format!(
            "the {name} takes toggle|open|close|left|right|float|width|size, not '{what}'"
        )),
    }
}

/// Apply `width <px>|default` (the docked width) or `size <w> [h]|default`
/// (the floating size; a width alone leaves the height as it was) to `size`.
/// A number outside `limits` is refused naming the panel.
fn size_words(
    size: &mut PanelSize,
    limits: &PanelLimits,
    name: &str,
    args: &[String],
) -> Result<(), String> {
    let what = args.first().map_or("", String::as_str);
    let first = args.get(1).map(String::as_str);
    match (what, first) {
        ("width", Some("default")) => size.dock_width = None,
        ("width", Some(_)) => {
            size.dock_width = Some(limits.check_dock_width(name, num_arg(args.get(1), "width")?)?);
        }
        ("width", None) => return Err("width takes a number of px, or default".to_string()),
        ("size", Some("default")) => {
            size.float_width = None;
            size.float_height = None;
        }
        ("size", Some(_)) => {
            let width = limits.check_float_width(name, num_arg(args.get(1), "width")?)?;
            let height = match args.get(2) {
                Some(_) => Some(limits.check_float_height(name, num_arg(args.get(2), "height")?)?),
                None => size.float_height,
            };
            size.float_width = Some(width);
            size.float_height = height;
        }
        ("size", None) => {
            return Err("size takes a width and a height in px, or default".to_string());
        }
        _ => unreachable!("size_words is called for width and size alone"),
    }
    Ok(())
}

/// What a panel verb's reply says about the panel: `closed`, or `open,
/// <side>`, then the size set for the side it is on (`320 px wide`, `520 x
/// 400`), which a panel at its defaults has none of.
fn placement_words(now: &PanelPlacement) -> String {
    if !now.open {
        return "closed".to_string();
    }
    let size = match now.side.as_str() {
        "float" => match (now.size.float_width, now.size.float_height) {
            (Some(w), Some(h)) => format!(", {w} x {h}"),
            (Some(w), None) => format!(", {w} px wide"),
            (None, Some(h)) => format!(", {h} px tall"),
            (None, None) => String::new(),
        },
        _ => now
            .size
            .dock_width
            .map(|w| format!(", {w} px wide"))
            .unwrap_or_default(),
    };
    format!("open, {}{size}", now.side)
}

fn on_off_knob<W: WallApi>(wall: &mut W, key: &str, how: Option<&String>) -> Result<bool, String> {
    let mode = how.map_or("toggle", String::as_str);
    if !matches!(mode, "toggle" | "on" | "off") {
        return Err(format!("takes toggle|on|off, not '{mode}'"));
    }
    let next = if mode == "toggle" {
        !wall.config_get(key)?.as_bool().unwrap_or(false)
    } else {
        mode == "on"
    };
    wall.config_set(key, Value::Bool(next))?;
    Ok(next)
}

fn fullscreen_reply(fs: FullscreenStatus) -> CommandReply {
    if fs.active {
        let target = fs.target.as_deref().unwrap_or("");
        let what = if fs.maximized {
            "maximized"
        } else {
            "fullscreen"
        };
        CommandReply::ok(
            format!("{what} {target}: {:.1} px a row", fs.line_px),
            Some(json!({ "fullscreen": fs.state })),
        )
    } else {
        CommandReply::ok("fullscreen off", Some(json!({ "fullscreen": Value::Null })))
    }
}

fn reg<W, F>(router: &mut CommandRouter<W>, name: &str, usage: &str, description: &str, mut f: F)
where
    W: WallApi + 'static,
    F: FnMut(&[String], &mut W) -> Result<CommandReply, String> + 'static,
{
    router.register(
        name,
        RegisterMeta {
            description,
            usage,
            returns: "",
        },
        move |args, wall, _meta| match f(args, wall) {
            Ok(reply) => Ok(reply),
            Err(msg) => Ok(CommandReply::err(crate::router::redact_relay_secrets(&msg))),
        },
    );
}

/// Register all 54 `wall.*` verbs from `wall/wallCommands.js` on `router`.
pub fn register_wall_commands<W: WallApi + 'static>(router: &mut CommandRouter<W>) {
    register_history_commands(router);
    reg(
        router,
        "wall.list",
        "",
        "Every terminal and group on the wall: shown, hidden, grouped",
        |_args, wall| {
            let s = wall.snapshot();
            let fmt_line = |t: &TerminalSummary| {
                let name_json = serde_json::to_string(&t.name).unwrap_or_default();
                let gen_suffix = t
                    .generation
                    .filter(|&g| g > 0)
                    .map_or(String::new(), |g| format!(" gen={g}"));
                let state_suffix = t
                    .conn_state
                    .as_ref()
                    .and_then(PanelConnState::title_pill)
                    .map_or(String::new(), |pill| format!(" [{pill}]"));
                format!(
                    "  {}{}{gen_suffix}{state_suffix}",
                    t.id,
                    if t.hidden {
                        format!(" (hidden) {name_json}")
                    } else {
                        format!(" {name_json}")
                    }
                )
            };
            let mut out = Vec::new();
            for g in &s.groups {
                let name_json = serde_json::to_string(&g.name).unwrap_or_default();
                let desc = format!("{}, gap {}", g.layout, fmt_num(g.gap));
                out.push(format!("{} {name_json} {desc}", g.id));
                for id in &g.members {
                    if let Some(t) = s.terminals.iter().find(|x| &x.id == id) {
                        out.push(fmt_line(t));
                    }
                }
            }
            let loose: Vec<&TerminalSummary> =
                s.terminals.iter().filter(|t| t.group.is_none()).collect();
            if !loose.is_empty() {
                out.push("ungrouped".to_string());
                for t in loose {
                    out.push(fmt_line(t));
                }
            }
            let text = if out.is_empty() {
                "(no terminals)".to_string()
            } else {
                out.join("\n")
            };
            Ok(CommandReply {
                text,
                data: Some(json!({
                    "terminals": s.terminals,
                    "groups": s.groups,
                    "selection": s.selection,
                })),
            })
        },
    );

    reg(
        router,
        "wall.hide",
        "<id…>",
        "Take terminals off the canvas; they keep running",
        |args, wall| {
            let ids = terminal_ids(wall, args, 1)?;
            for id in &ids {
                wall.hide(id)?;
            }
            Ok(CommandReply::ok(
                format!("hid {}", args.join(", ")),
                Some(json!({ "ids": args })),
            ))
        },
    );

    reg(
        router,
        "wall.show",
        "<id…>",
        "Bring hidden terminals back, at their own spots",
        |args, wall| {
            let ids = terminal_ids(wall, args, 1)?;
            for id in &ids {
                wall.show(id)?;
            }
            Ok(CommandReply::ok(
                format!("showed {}", args.join(", ")),
                Some(json!({ "ids": args })),
            ))
        },
    );

    reg(
        router,
        "wall.focus",
        "<id>",
        "Focus a terminal without moving the camera",
        |args, wall| {
            let first_slice = &args[..args.len().min(1)];
            let ids = terminal_ids(wall, first_slice, 1)?;
            let id = &ids[0];
            wall.focus(id)?;
            Ok(CommandReply::ok(
                format!("focused {id}"),
                Some(json!({ "id": id })),
            ))
        },
    );

    reg(
        router,
        "wall.agents.teams",
        "[on|off]",
        "Gather each agent and the agents it spawned into a group, its own terminal first and a sub-team nested as one cell, for agents already running too (the agentTeams knob): on, off, or with nothing, the teams there are",
        |args, wall| {
            match args.first().map(String::as_str) {
                None => {}
                Some("on") => {
                    wall.config_set("agentTeams", json!(true))?;
                }
                Some("off") => {
                    wall.config_set("agentTeams", json!(false))?;
                }
                Some(w) => return Err(format!("wall.agents.teams takes on or off, not '{w}'")),
            }
            let on = wall
                .config_get("agentTeams")
                .unwrap_or(Value::Null)
                .as_bool()
                .unwrap_or(false);
            let teams: Vec<Value> = wall
                .snapshot()
                .groups
                .iter()
                .filter_map(|g| {
                    g.team.as_ref().map(|lead| json!({ "group": g.id, "lead": lead, "parent": g.parent }))
                })
                .collect();
            let mut text = format!(
                "agent teams {} · {} team(s)",
                if on { "on" } else { "off" },
                teams.len()
            );
            for t in &teams {
                text.push_str(&format!(
                    "\n{} {}",
                    t["group"].as_str().unwrap_or(""),
                    t["lead"].as_str().unwrap_or("")
                ));
            }
            Ok(CommandReply::ok(text, Some(json!({ "on": on, "teams": teams }))))
        },
    );

    reg(
        router,
        "wall.focus.publish",
        "[on|off|any|<bot>]",
        "Publish the focused terminal to the agent bus (focus for client wall) for a voice bot to follow: on, off, any (for any bot), or a bot's name (for that bot only, and on); with nothing, what it publishes and what it last did",
        |args, wall| {
            let knob = |wall: &dyn WallApi, key: &str| wall.config_get(key).unwrap_or(Value::Null);
            match args.first().map(String::as_str) {
                None => {}
                Some("on") => {
                    wall.config_set("focusPublish", json!(true))?;
                }
                Some("off") => {
                    wall.config_set("focusPublish", json!(false))?;
                }
                Some(bot) => {
                    let bot = if bot == "any" { "" } else { bot };
                    wall.config_set("focusForBot", json!(bot))?;
                    wall.config_set("focusPublish", json!(true))?;
                }
            }
            let on = knob(wall, "focusPublish").as_bool().unwrap_or(false);
            let bot = knob(wall, "focusForBot").as_str().unwrap_or("").to_string();
            let last = wall.focus_publish_report();
            let mut text = format!(
                "focus publishing {} · for {}",
                if on { "on" } else { "off" },
                if bot.is_empty() { "any bot".to_string() } else { bot.clone() }
            );
            text.push_str(&format!("\nlast: {}", last.as_deref().unwrap_or("nothing published yet")));
            Ok(CommandReply::ok(text, Some(json!({ "on": on, "for_bot": bot, "last": last }))))
        },
    );

    reg(
        router,
        "wall.reveal",
        "<id>",
        "Show a terminal (if hidden), focus it and frame it",
        |args, wall| {
            let first_slice = &args[..args.len().min(1)];
            let ids = terminal_ids(wall, first_slice, 1)?;
            let id = &ids[0];
            wall.show(id)?;
            wall.focus_and_frame(id)?;
            Ok(CommandReply::ok(
                format!("revealed {id}"),
                Some(json!({ "id": id })),
            ))
        },
    );

    reg(
        router,
        "wall.spawn",
        "[x y]",
        "A new terminal, focused and framed; at x y (world) its window's top-left corner",
        |args, wall| {
            let at = if !args.is_empty() {
                Some(Point::new(
                    num_arg(args.first(), "x")?,
                    num_arg(args.get(1), "y")?,
                ))
            } else {
                None
            };
            let id = wall.spawn(at).map_err(|r| {
                if r.is_empty() {
                    "the spawn did not land".to_string()
                } else {
                    r
                }
            })?;
            let (suffix, at_val) = match at {
                Some(p) => (
                    format!(" at ({}, {})", fmt_num(p.x), fmt_num(p.y)),
                    json!({ "x": p.x, "y": p.y }),
                ),
                None => (String::new(), Value::Null),
            };
            Ok(CommandReply::ok(
                format!("spawned {id}{suffix}"),
                Some(json!({ "id": id, "at": at_val })),
            ))
        },
    );

    reg(
        router,
        "wall.fullscreen",
        "[toggle|on|off] [id]",
        "Fullscreen one terminal (default: the focused one), or back: to the column it was maximized from, else the canvas",
        |args, wall| {
            let what = args.first().map_or("toggle", String::as_str);
            let named = args.get(1).map(String::as_str);
            if !matches!(what, "toggle" | "on" | "off") {
                return Err(format!("fullscreen takes toggle|on|off, not '{what}'"));
            }
            if what == "off" {
                wall.fullscreen_exit()?;
                return Ok(fullscreen_reply(wall.fullscreen_info()));
            }
            if named.is_some_and(|n| wall.has_group(n)) {
                return Err(format!(
                    "fullscreen is one terminal: wall.maximize {} fills the view with a column",
                    named.unwrap_or_default()
                ));
            }
            let fs = wall.fullscreen_info();
            // Fullscreen on with nothing named: the toggle leaves it, focused
            // or not (a fullscreen adopted at boot focuses nothing).
            let id = match named {
                Some(name) => terminal_ids(wall, &[name.to_string()], 1)?.remove(0),
                None => match wall.focused_id() {
                    Some(id) => id,
                    None if what == "toggle" && fs.active && !fs.maximized => {
                        fs.id.clone().unwrap_or_default()
                    }
                    None => {
                        return Err(
                            "nothing focused to put fullscreen: focus one, or name a terminal"
                                .into(),
                        )
                    }
                },
            };
            let on_it = fs.active && !fs.maximized && (named.is_none() || fs.id.as_deref() == Some(&id));
            if what == "toggle" && on_it {
                // Back to the column it was maximized from, else the canvas.
                match fs.return_group.filter(|rg| wall.has_group(rg)) {
                    Some(rg) if wall.fullscreen_enter_group(&rg)? => {}
                    _ => wall.fullscreen_exit()?,
                }
            } else if !wall.fullscreen_enter_default(&id)? {
                return Err(format!("terminal '{id}' is hidden"));
            }
            Ok(fullscreen_reply(wall.fullscreen_info()))
        },
    );

    reg(
        router,
        "wall.maximize",
        "[toggle|on|off] [id|gid]",
        "Fill the view with a column (default: the focused terminal's; a terminal in none, alone), or back to the canvas",
        |args, wall| {
            let what = args.first().map_or("toggle", String::as_str);
            let named = args.get(1).map(String::as_str);
            if !matches!(what, "toggle" | "on" | "off") {
                return Err(format!("maximize takes toggle|on|off, not '{what}'"));
            }
            // With desktops, a desktop fills the view by being entered.
            if wall.desktops_on() {
                let entered = wall.desk_entered();
                let leave = what == "off" || (what == "toggle" && entered.is_some() && named.is_none());
                if leave {
                    let said = if entered.is_some() {
                        wall.desk_leave()?
                    } else {
                        "no desktop is entered".to_owned()
                    };
                    return Ok(CommandReply::ok(said, None));
                }
                let target = match named {
                    Some(n) => n.to_owned(),
                    None => wall
                        .focused_id()
                        .ok_or_else(|| "nothing to maximize: focus a pane, or name one".to_owned())?,
                };
                return Ok(CommandReply::ok(wall.desk_enter(&target)?, None));
            }
            let fs = wall.fullscreen_info();
            if what == "off" {
                if fs.maximized {
                    wall.fullscreen_exit()?;
                }
                return Ok(fullscreen_reply(wall.fullscreen_info()));
            }
            // A bare toggle while maximized leaves, whatever is focused.
            if what == "toggle" && fs.maximized && named.is_none() {
                wall.fullscreen_exit()?;
                return Ok(fullscreen_reply(wall.fullscreen_info()));
            }
            if let Some(gid) = named.filter(|n| wall.has_group(n)) {
                if what == "toggle" && fs.maximized && fs.group_id.as_deref() == Some(gid) {
                    wall.fullscreen_exit()?;
                } else if !wall.fullscreen_enter_group(gid)? {
                    return Err(format!("group '{gid}' has no shown member to maximize"));
                }
                return Ok(fullscreen_reply(wall.fullscreen_info()));
            }
            let id = match named {
                Some(name) => terminal_ids(wall, &[name.to_string()], 1)?.remove(0),
                None => match fs.id.clone().filter(|_| fs.active).or_else(|| wall.focused_id()) {
                    Some(id) => id,
                    None => {
                        return Err(
                            "nothing focused to maximize: focus one, or name a terminal or group"
                                .into(),
                        )
                    }
                },
            };
            let holds = match fs.group_id.as_deref() {
                Some(gid) => wall.group_of(&id).as_deref() == Some(gid),
                None => fs.id.as_deref() == Some(id.as_str()),
            };
            if what == "toggle" && fs.maximized && holds {
                wall.fullscreen_exit()?;
            } else if !wall.maximize_enter(&id)? {
                return Err(format!("terminal '{id}' is hidden"));
            }
            Ok(fullscreen_reply(wall.fullscreen_info()))
        },
    );

    reg(
        router,
        "wall.fullscreen.text",
        "<bigger|smaller|reset>",
        "The fullscreen terminal's text size: it re-wraps, and the size is remembered for it (reset: the canvas's size)",
        |args, wall| {
            let arg0 = args.first().map_or("", String::as_str);
            let dir = match arg0 {
                "bigger" => 1,
                "smaller" => -1,
                "reset" => 0,
                _ => {
                    return Err(format!(
                        "fullscreen text takes bigger|smaller|reset, not '{arg0}'"
                    ))
                }
            };
            let Some(px) = wall.fullscreen_text(dir)? else {
                return Err("no terminal is fullscreen".into());
            };
            Ok(CommandReply::ok(
                format!("fullscreen text {px:.1} px a row"),
                Some(json!({ "linePx": px })),
            ))
        },
    );

    reg(
        router,
        "wall.fit",
        "",
        "Ease the camera to fit every shown terminal",
        |_args, wall| {
            if wall.shown_order().is_empty() {
                return Err("no shown terminal to fit".into());
            }
            wall.fit_all()?;
            let n = wall.shown_order().len();
            Ok(CommandReply::ok(format!("fitting {n} terminal(s)"), None))
        },
    );

    reg(
        router,
        "wall.arrange",
        "[host|name] | auto [on|off|toggle]",
        "Lay the wall out in rows: each group and loose terminal on its section's row (by host: this host's agents, each other host's, then shells; or one row by name), then show it all; auto turns the rows (the strips knob) on or off",
        |args, wall| {
            let first = args.first().map(String::as_str);
            if first == Some("auto") {
                let now = wall.config_get("strips")?.as_bool().unwrap_or(false);
                let on = match args.get(1).map(String::as_str) {
                    None => {
                        return Ok(CommandReply::ok(
                            format!("strips are {}", if now { "on" } else { "off" }),
                            Some(json!({ "auto": now })),
                        ))
                    }
                    Some("on") => true,
                    Some("off") => false,
                    Some("toggle") => !now,
                    Some(other) => {
                        return Err(format!("wall.arrange auto: expected on, off or toggle, got '{other}'"))
                    }
                };
                wall.config_set("strips", json!(on))?;
                let moved = if on { wall.arrange(None)? } else { 0 };
                return Ok(CommandReply::ok(
                    if on {
                        format!("strips on: {moved} moved")
                    } else {
                        "strips off".to_owned()
                    },
                    Some(json!({ "auto": on, "moved": moved })),
                ));
            }
            let by = match first {
                None => None,
                Some(word) => Some(crate::arrange::ArrangeBy::parse(word).ok_or_else(|| {
                    format!("wall.arrange: expected host, name or auto, got '{word}'")
                })?),
            };
            let moved = wall.arrange(by)?;
            Ok(CommandReply::ok(
                format!("arranged: {moved} moved"),
                Some(json!({ "moved": moved })),
            ))
        },
    );

    reg(
        router,
        "wall.strip.focus",
        "<left|right|up|down|first|last>",
        "Focus along the rows: the unit left or right on the row, up or down within a column and past it to the row above or below, the row's first or last; the camera pans the least it must (strips off: the pane that way)",
        |args, wall| {
            let dir = args.first().map_or("", String::as_str);
            let from = wall.focused_id();
            let to = wall.strip_focus(dir)?;
            let msg = match &to {
                Some(t) => format!("focused {t}"),
                None => format!("nothing {dir} of {}", from.as_deref().unwrap_or("nothing")),
            };
            Ok(CommandReply::ok(msg, Some(json!({ "id": to }))))
        },
    );

    reg(
        router,
        "wall.strip.move",
        "<left|right|up|down>",
        "Move the focused terminal's unit along its row, or the terminal within its column and past its end to the row above or below (past the last row: a new row); strips off: the pane within its group",
        |args, wall| {
            let dir = args.first().map_or("", String::as_str);
            let said = wall.strip_move(dir)?;
            Ok(CommandReply::ok(said, None))
        },
    );

    reg(
        router,
        "wall.strip.consume",
        "<left|right> [id]",
        "A terminal (default: the focused one; a named one is focused first) joins the column that way, or, in a column with others, leaves it for a column of its own on that side (strips off: focus the next or previous pane)",
        |args, wall| {
            let dir = args.first().map_or("", String::as_str);
            let id = match args.get(1) {
                Some(named) => Some(terminal_ids(wall, std::slice::from_ref(named), 1)?.remove(0)),
                None => None,
            };
            let said = wall.strip_consume(dir, id.as_deref())?;
            Ok(CommandReply::ok(said, None))
        },
    );

    reg(
        router,
        "wall.strip.float",
        "[on|off|toggle] [id]",
        "Take a column (named by its id) or a terminal's unit (default: the focused one's) off the rows (it stays where it is and nothing lays it out), or put it back on its row",
        |args, wall| {
            let id = match args.get(1) {
                Some(named) if wall.group_info(named).is_ok() => Some(named.clone()),
                Some(named) => Some(terminal_ids(wall, std::slice::from_ref(named), 1)?.remove(0)),
                None => None,
            };
            let said = wall.strip_float(args.first().map(String::as_str), id.as_deref())?;
            Ok(CommandReply::ok(said, None))
        },
    );

    reg(
        router,
        "wall.strip.sort",
        "",
        "Put each row's groups and terminals in name order, once (new ones still open right of the focused one)",
        |_args, wall| {
            let n = wall.strip_sort()?;
            Ok(CommandReply::ok(
                format!("sorted: {n} row(s) changed order"),
                Some(json!({ "rows": n })),
            ))
        },
    );

    reg(
        router,
        "wall.desk.enter",
        "<id>",
        "Enter a desktop (by its id, or a pane's: its desktop, that pane active): the camera frames the desktop's view, with no resize (⌘1…⌘9, a click on its header)",
        |args, wall| {
            let Some(id) = args.first().filter(|a| !a.is_empty()) else {
                return Err("name a desktop".into());
            };
            let said = wall.desk_enter(id)?;
            Ok(CommandReply::ok(said, None))
        },
    );

    reg(
        router,
        "wall.desk.size",
        "<w> <h>|fit [desktop]",
        "Give a desktop (default: the focused pane's) its own view size in world units, its columns laid out for it; fit: back to the canvas viewport's",
        |args, wall| {
            let (size, rest) = match args.first().map(String::as_str) {
                Some("fit") => (None, &args[1..]),
                Some(w) => {
                    let parse = |v: Option<&String>, what: &str| -> Result<f64, String> {
                        v.and_then(|v| v.parse::<f64>().ok())
                            .filter(|v| v.is_finite() && *v > 0.0)
                            .ok_or_else(|| format!("wall.desk.size: {what} must be a number above 0"))
                    };
                    let w = parse(Some(&w.to_owned()), "w")?;
                    let h = parse(args.get(1), "h")?;
                    (Some((w, h)), args.get(2..).unwrap_or(&[]))
                }
                None => return Err("wall.desk.size takes <w> <h> or fit".into()),
            };
            let said = wall.desk_size(size, rest.first().map(String::as_str))?;
            Ok(CommandReply::ok(said, None))
        },
    );

    reg(
        router,
        "wall.desk.scale",
        "<f> [desktop]",
        "Draw a desktop (default: the focused pane's) larger or smaller than laid out (1 = as laid out); its panes keep their sizes",
        |args, wall| {
            let scale = args
                .first()
                .and_then(|v| v.parse::<f64>().ok())
                .filter(|v| v.is_finite() && *v > 0.0)
                .ok_or_else(|| "wall.desk.scale: a number above 0".to_owned())?;
            let said = wall.desk_scale(scale, args.get(1).map(String::as_str))?;
            Ok(CommandReply::ok(said, None))
        },
    );

    reg(
        router,
        "wall.desk.send",
        "<desktop> [id]",
        "Move a pane (default: the focused one) into another desktop, as a new column right of its active one; focus goes with it",
        |args, wall| {
            let Some(to) = args.first().filter(|a| !a.is_empty()) else {
                return Err("name a desktop".into());
            };
            let said = wall.desk_send_to(to, args.get(1).map(String::as_str))?;
            Ok(CommandReply::ok(said, None))
        },
    );

    reg(
        router,
        "wall.desk.leave",
        "",
        "Leave the entered desktop for the canvas, the camera back where it was (⌘Esc)",
        |_args, wall| {
            let said = wall.desk_leave()?;
            Ok(CommandReply::ok(said, None))
        },
    );

    reg(
        router,
        "wall.desk.focus",
        "<left|right|up|down|first|last>",
        "Focus the column or pane that way in the focused pane's desktop (⌘←→↑↓, ⌘Home/End); past a column's end, the desktop above or below",
        |args, wall| {
            let dir = args.first().map_or("", String::as_str);
            let to = wall.desk_focus(dir)?;
            Ok(CommandReply::ok(
                to.as_deref().map_or_else(|| "focus stays".to_owned(), |t| format!("focus {t}")),
                Some(json!({ "focused": to })),
            ))
        },
    );

    reg(
        router,
        "wall.desk.move",
        "<left|right|up|down>",
        "Move the focused pane's column left or right in its desktop, or the pane up or down its column (⌘⇧←→↑↓); past the end, to the desktop above or below",
        |args, wall| {
            let said = wall.desk_move(args.first().map_or("", String::as_str))?;
            Ok(CommandReply::ok(said, None))
        },
    );

    reg(
        router,
        "wall.desk.consume",
        "<left|right>",
        "The focused pane joins the column that way when alone, or leaves its column for one of its own (⌘[ ⌘])",
        |args, wall| {
            let said = wall.desk_consume(args.first().map_or("", String::as_str))?;
            Ok(CommandReply::ok(said, None))
        },
    );

    reg(
        router,
        "wall.desk.width",
        "<next|prev>",
        "Step the focused pane's column through the columnWidths presets (⌘R / ⌘⇧R)",
        |args, wall| {
            let forward = match args.first().map_or("", String::as_str) {
                "next" => true,
                "prev" => false,
                other => return Err(format!("wall.desk.width takes next or prev, not '{other}'")),
            };
            Ok(CommandReply::ok(wall.desk_width(forward)?, None))
        },
    );

    reg(
        router,
        "wall.desk.height",
        "<next|prev|reset>",
        "Step the focused pane's height through the deskHeights presets, the column's others sharing the rest; reset: equal shares",
        |args, wall| {
            let step = match args.first().map_or("", String::as_str) {
                "next" => Some(true),
                "prev" => Some(false),
                "reset" => None,
                other => {
                    return Err(format!(
                        "wall.desk.height takes next, prev or reset, not '{other}'"
                    ))
                }
            };
            Ok(CommandReply::ok(wall.desk_height(step)?, None))
        },
    );

    reg(
        router,
        "wall.desk.full",
        "[toggle|on|off]",
        "The focused pane's column at the view's full width, or back to its own (⌘F)",
        |args, wall| {
            let on = match args.first().map_or("toggle", String::as_str) {
                "toggle" => None,
                "on" => Some(true),
                "off" => Some(false),
                other => return Err(format!("wall.desk.full takes toggle|on|off, not '{other}'")),
            };
            Ok(CommandReply::ok(wall.desk_full(on)?, None))
        },
    );

    reg(
        router,
        "wall.desk.display",
        "[toggle|stacked|tabbed]",
        "The focused pane's column stacked (every pane shown) or tabbed (one at a time) (⌘E)",
        |args, wall| {
            let tabbed = match args.first().map_or("toggle", String::as_str) {
                "toggle" => None,
                "stacked" => Some(false),
                "tabbed" => Some(true),
                other => {
                    return Err(format!(
                        "wall.desk.display takes toggle|stacked|tabbed, not '{other}'"
                    ))
                }
            };
            Ok(CommandReply::ok(wall.desk_display(tabbed)?, None))
        },
    );

    reg(
        router,
        "wall.go",
        "<n|unit>",
        "Focus and frame the unit with that id, or the nth group or loose terminal (reading order, ⌘1…⌘9)",
        |args, wall| {
            let Some(arg) = args.first().filter(|a| !a.is_empty()) else {
                return Err("wall.go: expected a number from 1 or a unit id".to_owned());
            };
            match wall.go_to_unit_id(arg) {
                Ok(id) => Ok(CommandReply::ok(
                    format!("went to {id}"),
                    Some(json!({ "id": id })),
                )),
                Err(id_err) => {
                    if let Ok(n) = arg.parse::<usize>() {
                        if n == 0 {
                            return Err("wall.go: expected a number from 1".to_owned());
                        }
                        let id = wall.go_to_unit(n)?;
                        return Ok(CommandReply::ok(
                            format!("went to {id}"),
                            Some(json!({ "id": id, "n": n })),
                        ));
                    }
                    Err(id_err)
                }
            }
        },
    );

    reg(
        router,
        "wall.attention",
        "[next|prev]",
        "Focus and frame the next or previous terminal whose agent is waiting on you, in row order (⌘J / ⌘⇧J)",
        |args, wall| {
            let dir = match args.first().map_or("next", String::as_str) {
                "next" => 1,
                "prev" => -1,
                other => {
                    return Err(format!(
                        "wall.attention takes next or prev, not '{other}'"
                    ))
                }
            };
            let to = wall.attention(dir)?;
            let msg = match &to {
                Some(id) => format!("focused {id}"),
                None => "no agent waiting".to_owned(),
            };
            Ok(CommandReply::ok(msg, Some(json!({ "id": to }))))
        },
    );

    reg(
        router,
        "wall.column.width",
        "<next|prev>",
        "Cycle the focused column (or terminal) through the columnWidths presets (fractions of the view at reading zoom; ⌘R / ⌘⇧R)",
        |args, wall| {
            let dir = match args.first().map_or("", String::as_str) {
                "next" => 1,
                "prev" => -1,
                other => {
                    return Err(format!(
                        "wall.column.width takes next or prev, not '{other}'"
                    ))
                }
            };
            let (id, fraction, members) = wall.cycle_column_width(dir)?;
            let pct = (fraction * 100.0).round() as u32;
            Ok(CommandReply::ok(
                format!("{id}: width {pct}% ({members} member(s))"),
                Some(json!({ "id": id, "fraction": fraction, "members": members })),
            ))
        },
    );

    reg(
        router,
        "wall.overview",
        "[toggle|on|off]",
        "Zoom out to every row (⌘O): click a unit to focus and frame it, or press Esc / ⌘O to put the camera back",
        |args, wall| {
            let what = args.first().map_or("toggle", String::as_str);
            if !matches!(what, "toggle" | "on" | "off") {
                return Err(format!(
                    "wall.overview takes toggle, on or off, not '{what}'"
                ));
            }
            let active = wall.overview(what)?;
            Ok(CommandReply::ok(
                if active { "overview on" } else { "overview off" },
                Some(json!({ "overview": active })),
            ))
        },
    );

    reg(
        router,
        "wall.pan",
        "<x> <y>",
        "Center the visible viewport on world coordinates (x, y) at the current zoom",
        |args, wall| {
            let x: f64 = args
                .first()
                .and_then(|s| s.parse().ok())
                .filter(|v: &f64| v.is_finite())
                .ok_or_else(|| "wall.pan: expected finite <x> <y>".to_owned())?;
            let y: f64 = args
                .get(1)
                .and_then(|s| s.parse().ok())
                .filter(|v: &f64| v.is_finite())
                .ok_or_else(|| "wall.pan: expected finite <x> <y>".to_owned())?;
            wall.pan_to(x, y)?;
            Ok(CommandReply::ok(
                format!("panned to ({x:.1}, {y:.1})"),
                Some(json!({ "x": x, "y": y })),
            ))
        },
    );

    reg(
        router,
        "wall.close",
        "<id>",
        "Close a terminal and forget it — detaches remote and agent panels, kills local shells in termd",
        |args, wall| {
            let first_slice = &args[..args.len().min(1)];
            let ids = terminal_ids(wall, first_slice, 1)?;
            wall.close_terminal(&ids[0])
        },
    );

    reg(
        router,
        "wall.rename",
        "<id> [name…]",
        "Name a terminal; empty gives back its agent's name or its program's title",
        |args, wall| {
            let first_slice = &args[..args.len().min(1)];
            let ids = terminal_ids(wall, first_slice, 1)?;
            let id = &ids[0];
            let name = args.get(1..).unwrap_or(&[]).join(" ");
            wall.rename_terminal(id, &name)?;
            let now = wall.terminal_name(id);
            Ok(CommandReply::ok(
                format!("{id} is \"{now}\""),
                Some(json!({ "id": id, "name": now })),
            ))
        },
    );

    reg(
        router,
        "wall.select",
        "[<id…>|all|none]",
        "Select exactly these terminals (all: every shown one; none clears)",
        |args, wall| {
            let ids = match args {
                [one] if one == "none" => Vec::new(),
                [one] if one == "all" => wall.shown_order(),
                _ => terminal_ids(wall, args, 0)?,
            };
            wall.select(&ids)?;
            let sel = wall.selection();
            Ok(CommandReply::ok(
                format!("selected {}", ids.len()),
                Some(json!({ "selection": sel })),
            ))
        },
    );

    reg(
        router,
        "wall.select.add",
        "<id…>",
        "Add terminals to the selection",
        |args, wall| {
            let add_ids = terminal_ids(wall, args, 1)?;
            let mut next = wall.selection();
            for id in add_ids {
                if !next.contains(&id) {
                    next.push(id);
                }
            }
            wall.select(&next)?;
            let sel = wall.selection();
            Ok(CommandReply::ok(
                format!("selected {}", sel.len()),
                Some(json!({ "selection": sel })),
            ))
        },
    );

    reg(
        router,
        "wall.select.toggle",
        "<id>",
        "Add a terminal to the selection, or take it out",
        |args, wall| {
            let first_slice = &args[..args.len().min(1)];
            let ids = terminal_ids(wall, first_slice, 1)?;
            let id = &ids[0];
            let mut next = wall.selection();
            if let Some(pos) = next.iter().position(|x| x == id) {
                next.remove(pos);
            } else {
                next.push(id.clone());
            }
            wall.select(&next)?;
            let sel = wall.selection();
            Ok(CommandReply::ok(
                format!("selected {}", sel.len()),
                Some(json!({ "selection": sel })),
            ))
        },
    );

    reg(
        router,
        "wall.copy",
        "[id]",
        "Copy a terminal's selected text (default: the focused terminal's) to the system clipboard",
        |args, wall| {
            let id = text_target(wall, args)?;
            let text = wall.terminal_selection_text(&id);
            if text.is_empty() {
                return Err(format!("nothing is selected in {id}"));
            }
            if let Err(e) = wall.write_clipboard(&text) {
                wall.notify(&format!("copy: {e}"));
                return Err(e);
            }
            let chars = text.chars().count();
            Ok(CommandReply::ok(
                format!("copied {chars} characters from {id}"),
                Some(json!({ "id": id, "text": text })),
            ))
        },
    );

    reg(
        router,
        "wall.paste",
        "[id] [selection]",
        "Paste into a terminal (default: the focused one) as the paste chord does: the system clipboard, or with `selection` the wall's selection clipboard (what a middle-click pastes)",
        |args, wall| {
            let from_selection = args.last().is_some_and(|s| s == "selection");
            let target_args = if from_selection {
                &args[..args.len() - 1]
            } else {
                args
            };
            let id = text_target(wall, target_args)?;
            let text = if from_selection {
                wall.selection_clipboard()
            } else {
                match wall.request_clipboard_paste(&id) {
                    Ok(Some(t)) => t,
                    Ok(None) => {
                        return Ok(CommandReply::ok(
                            format!("requested clipboard paste into {id}"),
                            Some(json!({ "id": id, "pending": true })),
                        ));
                    }
                    Err(e) => {
                        wall.notify(&format!("paste: {e}"));
                        return Err(e);
                    }
                }
            };
            if text.is_empty() {
                return Err(if from_selection {
                    "the selection clipboard is empty (select some text first)".into()
                } else {
                    "the clipboard holds no text".into()
                });
            }
            if !wall.paste_into_terminal(&id, &text)? {
                return Err(format!("{id} has no input route (no adapter owns it)"));
            }
            let chars = text.chars().count();
            let utf16_len = text.encode_utf16().count();
            let suffix = if from_selection {
                " from the selection clipboard"
            } else {
                ""
            };
            Ok(CommandReply::ok(
                format!("pasted {chars} characters into {id}{suffix}"),
                Some(json!({ "id": id, "length": utf16_len })),
            ))
        },
    );

    reg(
        router,
        "wall.group",
        "[<id…>]",
        "Gather terminals (default: the selection) into a new group",
        |args, wall| {
            let ids = if !args.is_empty() {
                terminal_ids(wall, args, 1)?
            } else {
                wall.selection()
            };
            if ids.is_empty() {
                return Err(
                    "nothing selected — lasso some terminals (Shift+drag) or name them".into(),
                );
            }
            let gid = wall.group_create(&ids)?;
            wall.select(&[])?;
            let name = wall.group_name(&gid)?;
            Ok(CommandReply::ok(
                format!("{gid} \"{name}\" gathers {}", ids.join(", ")),
                Some(json!({ "gid": gid, "members": ids })),
            ))
        },
    );

    reg(
        router,
        "wall.group.add",
        "<gid> <id…>",
        "Add terminals to a group, moving them out of any other; a group named instead gives it all its terminals (one undo step)",
        |args, wall| {
            let gid = args.first().map_or("", String::as_str);
            let rest = args.get(1..).unwrap_or(&[]);
            let (merged, terms): (Vec<String>, Vec<String>) =
                rest.iter().cloned().partition(|a| wall.has_group(a));
            if !terms.is_empty() || merged.is_empty() {
                let ids = terminal_ids(wall, &terms, 1)?;
                wall.group_add(gid, &ids)?;
            }
            // Columns are one level deep: a group named joins by its terminals.
            for other in merged.iter().filter(|o| o.as_str() != gid) {
                let ids = wall.group_info(other)?.members;
                wall.group_add(gid, &ids)?;
            }
            let g = wall.group_info(gid)?;
            let mut said = format!("{gid} has {}", g.members.len());
            if !merged.is_empty() {
                said.push_str(&format!(", {}'s terminals among them", merged.join(", ")));
            }
            Ok(CommandReply::ok(said, Some(json!({ "gid": gid, "merged": merged }))))
        },
    );

    reg(
        router,
        "wall.group.nest",
        "<gid> <in-gid>",
        "Retired: columns are one level deep, so a group holds terminals, never another group",
        |_args, _wall| {
            Err(
                "columns are one level deep: a group holds terminals, not groups; \
                 set them side by side, or add one's terminals to the other (wall.group.add)"
                    .into(),
            )
        },
    );

    reg(
        router,
        "wall.group.remove",
        "<id…>",
        "Take terminals out of their group; they stay where they are",
        |args, wall| {
            let ids = terminal_ids(wall, args, 1)?;
            wall.group_remove(&ids)?;
            Ok(CommandReply::ok(
                format!("took {} out", args.join(", ")),
                Some(json!({ "ids": args })),
            ))
        },
    );

    reg(
        router,
        "wall.ungroup",
        "<gid>",
        "Dissolve a group; its terminals stay where they are",
        |args, wall| {
            let Some(gid) = args.first().filter(|s| !s.is_empty()) else {
                return Err("name a group".into());
            };
            wall.group_ungroup(gid)?;
            Ok(CommandReply::ok(
                format!("dissolved {gid}"),
                Some(json!({ "gid": gid })),
            ))
        },
    );

    reg(
        router,
        "wall.group.layout",
        "<gid> stack|tabs [gap]",
        "Show a column's terminals top to bottom (stack), or one at a time with a tab each (tabs)",
        |args, wall| {
            let gid = args.first().map_or("undefined", String::as_str);
            let layout = args.get(1).map_or("undefined", String::as_str);
            if !matches!(layout, "stack" | "tabs") {
                return Err(format!("a layout is 'stack' or 'tabs', not '{layout}'"));
            }
            let gap = match args.get(2) {
                Some(g) => Some(num_arg(Some(g), "gap")?),
                None => None,
            };
            wall.group_set_layout(gid, layout, gap)?;
            let g = wall.group_info(gid)?;
            Ok(CommandReply::ok(
                format!("{gid} is {layout}"),
                Some(json!({ "gid": gid, "group": g })),
            ))
        },
    );

    reg(
        router,
        "wall.column.tabs",
        "[toggle|on|off] [gid|id]",
        "Turn a column (default: the focused terminal's) to tabs, one terminal shown at a time, or back to a stack",
        |args, wall| {
            let how = args.first().map_or("toggle", String::as_str);
            if !matches!(how, "toggle" | "on" | "off") {
                return Err(format!("tabs take toggle|on|off, not '{how}'"));
            }
            let named = args.get(1).map(String::as_str);
            let gid = match named {
                Some(n) if wall.has_group(n) => n.to_string(),
                Some(n) => {
                    let id = terminal_ids(wall, &[n.to_string()], 1)?.remove(0);
                    wall.group_of(&id)
                        .ok_or_else(|| format!("'{id}' is in no column"))?
                }
                None => {
                    let id = wall
                        .focused_id()
                        .ok_or_else(|| "nothing focused: focus a terminal in a column, or name one".to_string())?;
                    wall.group_of(&id)
                        .ok_or_else(|| format!("'{id}' is in no column"))?
                }
            };
            let tabs = match how {
                "on" => true,
                "off" => false,
                _ => wall.group_info(&gid)?.layout != "tabs",
            };
            let layout = if tabs { "tabs" } else { "stack" };
            wall.group_set_layout(&gid, layout, None)?;
            Ok(CommandReply::ok(
                format!("{gid} is {layout}"),
                Some(json!({ "gid": gid, "layout": layout })),
            ))
        },
    );

    reg(
        router,
        "wall.split",
        "<down|right> [id]",
        "A new terminal beside one (default: the focused one): down, below it in its column; right, a column of its own to its right",
        |args, wall| {
            let dir = args.first().map_or("", String::as_str);
            if dir != "right" && dir != "down" {
                return Err(format!("a new terminal goes down or right, not '{dir}'"));
            }
            let id = match args.get(1) {
                Some(named) => Some(terminal_ids(wall, std::slice::from_ref(named), 1)?.remove(0)),
                None => wall.focused_id(),
            };
            let born = wall.split_terminal(dir, id.as_deref())?;
            let gid = wall.group_of(&born);
            let id_disp = id.as_deref().unwrap_or("null");
            Ok(CommandReply::ok(
                format!("split {id_disp} {dir}: {born}"),
                Some(json!({ "id": born, "gid": gid })),
            ))
        },
    );

    reg(
        router,
        "wall.pane",
        "<left|right|up|down>",
        "Focus the pane (or the nearest window) next to the focused terminal that way",
        |args, wall| {
            let dir = args.first().map_or("", String::as_str);
            if !matches!(dir, "left" | "right" | "up" | "down") {
                return Err(format!("a pane is left, right, up or down, not '{dir}'"));
            }
            let from = wall.focused_id();
            let to = wall.focus_pane(dir)?;
            let msg = match &to {
                Some(t) => format!("focused {t}"),
                None => format!("nothing {dir} of {}", from.as_deref().unwrap_or("nothing")),
            };
            Ok(CommandReply::ok(msg, Some(json!({ "id": to }))))
        },
    );

    reg(
        router,
        "wall.pane.move",
        "<left|right|up|down> [id]",
        "Move a terminal (default: the focused one) a step up or down its column, trading places with the one there",
        |args, wall| {
            let dir = args.first().map_or("", String::as_str);
            if !matches!(dir, "left" | "right" | "up" | "down") {
                return Err(format!("a pane moves left, right, up or down, not '{dir}'"));
            }
            let id = match args.get(1) {
                Some(named) => Some(terminal_ids(wall, std::slice::from_ref(named), 1)?.remove(0)),
                None => wall.focused_id(),
            };
            let Some(id) = id else {
                return Err("no terminal to move: focus one, or name it".into());
            };
            let other = wall.group_move_pane(&id, dir)?;
            let msg = match &other {
                Some(o) => format!("{id} traded places with {o}"),
                None => format!("nothing {dir} of {id} in its group"),
            };
            Ok(CommandReply::ok(msg, Some(json!({ "id": id, "with": other }))))
        },
    );

    reg(
        router,
        "wall.focus.history",
        "<back|forward>",
        "Step back or forward through previously focused terminals",
        |args, wall| {
            let arg0 = args.first().map_or("", String::as_str);
            let dir = match arg0 {
                "back" => -1,
                "forward" => 1,
                _ => return Err(format!("focus history takes back or forward, not '{arg0}'")),
            };
            let to = wall.step_focus_history(dir)?;
            let msg = match &to {
                Some(t) => format!("focused {t}"),
                None => format!("no {arg0} terminal in focus history"),
            };
            Ok(CommandReply::ok(msg, Some(json!({ "id": to }))))
        },
    );

    reg(
        router,
        "wall.group.bars",
        "<gid> [toggle|on|off]",
        "Show or hide a split's pane title bars",
        |args, wall| {
            let gid = args.first().map_or("undefined", String::as_str);
            let how = args.get(1).map_or("toggle", String::as_str);
            if !matches!(how, "toggle" | "on" | "off") {
                return Err(format!("bars take toggle|on|off, not '{how}'"));
            }
            let g = wall.group_info(gid)?;
            let on = if how == "toggle" {
                !g.bars.unwrap_or(false)
            } else {
                how == "on"
            };
            wall.group_set_bars(gid, on)?;
            Ok(CommandReply::ok(
                format!("{gid} bars {}", if on { "shown" } else { "hidden" }),
                Some(json!({ "gid": gid, "bars": on })),
            ))
        },
    );

    reg(
        router,
        "wall.group.gap",
        "<gid> <n>",
        "Set a tiled group's gap (world units)",
        |args, wall| {
            let gid = args.first().map_or("undefined", String::as_str);
            let gap = num_arg(args.get(1), "gap")?;
            wall.group_set_gap(gid, gap)?;
            Ok(CommandReply::ok(
                format!("{gid} gap {}", args[1]),
                Some(json!({ "gid": gid })),
            ))
        },
    );

    reg(
        router,
        "wall.group.rename",
        "<gid> [name…]",
        "Name a group; empty names it for its members again",
        |args, wall| {
            let gid = args.first().map_or("undefined", String::as_str);
            let name = args.get(1..).unwrap_or(&[]).join(" ");
            wall.group_rename(gid, &name)?;
            let now = wall.group_name(gid)?;
            Ok(CommandReply::ok(
                format!("{gid} is \"{now}\""),
                Some(json!({ "gid": gid, "name": now })),
            ))
        },
    );

    reg(
        router,
        "wall.group.move",
        "<gid> <dx> <dy>",
        "Move a whole group by (dx, dy) world units",
        |args, wall| {
            let gid = args.first().map_or("undefined", String::as_str);
            let dx = num_arg(args.get(1), "dx")?;
            let dy = num_arg(args.get(2), "dy")?;
            wall.group_move(gid, dx, dy)?;
            Ok(CommandReply::ok(
                format!("moved {gid}"),
                Some(json!({ "gid": gid })),
            ))
        },
    );

    reg(
        router,
        "wall.group.frame",
        "<gid>",
        "Ease the camera to fit a group's shown members",
        |args, wall| {
            let gid = args.first().map_or("undefined", String::as_str);
            if !wall.frame_group(gid)? {
                return Err(format!("group '{gid}' has no shown member to frame"));
            }
            Ok(CommandReply::ok(
                format!("framed {gid}"),
                Some(json!({ "gid": gid })),
            ))
        },
    );

    reg(
        router,
        "wall.sidebar",
        "[toggle|open|close|left|right|float [x y]|width <px>|size <w> [h]|mode [group|host|toggle]]",
        "Open, close, place or size the sidebar (width: docked; size: floating; default resets), or list it by group or by host",
        |args, wall| {
            if args.first().map(String::as_str) == Some("mode") {
                let current = wall
                    .panel(PanelKind::Sidebar)
                    .mode
                    .as_deref()
                    .and_then(SidebarMode::parse)
                    .unwrap_or_default();
                let next = match args.get(1).map(String::as_str) {
                    None => current,
                    Some("toggle") => current.other(),
                    Some(word) => SidebarMode::parse(word).ok_or_else(|| {
                        format!("the sidebar lists by group|host (or toggle), not '{word}'")
                    })?,
                };
                if next != current {
                    wall.set_panel(
                        PanelKind::Sidebar,
                        PanelPatch {
                            mode: Some(next.as_str().to_string()),
                            ..PanelPatch::default()
                        },
                    );
                }
                return Ok(CommandReply::ok(
                    format!("sidebar lists by {}", next.as_str()),
                    Some(json!({ "sidebar": wall.panel(PanelKind::Sidebar) })),
                ));
            }
            place_panel(wall, PanelKind::Sidebar, "sidebar", args)?;
            let now = wall.panel(PanelKind::Sidebar);
            let state = placement_words(&now);
            Ok(CommandReply::ok(
                format!("sidebar {state}"),
                Some(json!({ "sidebar": now })),
            ))
        },
    );

    reg(
        router,
        "wall.sidebar.collapse",
        "<gid> [toggle|on|off]",
        "Fold or unfold a group's members in the sidebar",
        |args, wall| {
            let gid = args.first().map_or("undefined", String::as_str);
            wall.group_info(gid)?;
            let how = args.get(1).map_or("toggle", String::as_str);
            let mut cur = wall.panel(PanelKind::Sidebar).collapsed;
            let has = cur.iter().any(|x| x == gid);
            let on = match how {
                "toggle" => !has,
                "on" => true,
                "off" => false,
                _ => return Err(format!("collapse takes toggle|on|off, not '{how}'")),
            };
            if on && !has {
                cur.push(gid.to_string());
            } else if !on {
                cur.retain(|x| x != gid);
            }
            wall.set_panel(
                PanelKind::Sidebar,
                PanelPatch {
                    collapsed: Some(cur),
                    ..PanelPatch::default()
                },
            );
            Ok(CommandReply::ok(
                format!("{gid} {}", if on { "folded" } else { "unfolded" }),
                Some(json!({ "gid": gid, "collapsed": on })),
            ))
        },
    );

    reg(
        router,
        "wall.status",
        "[toggle|open|close|left|right|float [x y]|width <px>|size <w> [h]]",
        "Open, close, place or size the termd status window (width: docked; size: floating; default resets)",
        |args, wall| {
            place_panel(wall, PanelKind::Status, "status window", args)?;
            let now = wall.panel(PanelKind::Status);
            let termd = wall.termd_state();
            let state = placement_words(&now);
            Ok(CommandReply::ok(
                format!("status window {state} · termd {termd}"),
                Some(json!({ "window": now, "termd": termd })),
            ))
        },
    );

    reg(
        router,
        "wall.status.dismiss",
        "",
        "Put away the termd-lost notice",
        |_args, wall| {
            let msg = if wall.termd_dismiss_lost() {
                "dismissed the termd-lost notice"
            } else {
                "no termd-lost notice to dismiss"
            };
            Ok(CommandReply::ok(msg, None))
        },
    );

    reg(
        router,
        "wall.menu",
        "terminal <id> [x y] | group <gid> [x y] | canvas [x y] | row <id> [x y] | agent <name[@host]> [x y] | close",
        "Open the right-click menu on a terminal, a group or the canvas (at canvas px), on a terminal's or an agent's row in the sidebar, or close it",
        |args, wall| {
            let kind = args.first().map_or("undefined", String::as_str);
            if kind == "close" {
                wall.close_menu();
                return Ok(CommandReply::ok("menu closed", None));
            }
            if !matches!(kind, "terminal" | "group" | "canvas" | "row" | "agent") {
                return Err(format!(
                    "the menu opens on terminal|group|canvas|row|agent (or close), not '{kind}'"
                ));
            }
            let (id_opt, rest): (Option<&str>, &[String]) = if kind == "canvas" {
                (None, args.get(1..).unwrap_or(&[]))
            } else {
                let id = args.get(1).map_or("", String::as_str);
                if id.is_empty() {
                    return Err(match kind {
                        "row" => "name a terminal".to_string(),
                        "agent" => "name an agent".to_string(),
                        _ => format!("name a {kind}"),
                    });
                }
                (Some(id), args.get(2..).unwrap_or(&[]))
            };

            let at = if !rest.is_empty() {
                Point::new(num_arg(rest.first(), "x")?, num_arg(rest.get(1), "y")?)
            } else if kind == "terminal" {
                let id = id_opt.expect("checked non-canvas");
                if !wall.is_shown(id) {
                    return Err(if wall.has_terminal(id) {
                        format!("terminal '{id}' is hidden")
                    } else {
                        format!("no terminal '{id}'")
                    });
                }
                let b = wall.terminal_screen_box(id)?;
                Point::new(js_round(b.left + 12.0), js_round(b.top + 12.0))
            } else if kind == "group" {
                let gid = id_opt.expect("checked non-canvas");
                let Some(b) = wall.group_header_screen_box(gid)? else {
                    return Err(format!("group '{gid}' has no header on the canvas"));
                };
                Point::new(js_round(b.left), js_round(b.bottom))
            } else {
                let (vw, vh) = wall.view_size();
                Point::new(js_round(vw / 2.0), js_round(vh / 2.0))
            };

            let target = match kind {
                "terminal" => MenuTarget::Terminal {
                    id: id_opt.expect("terminal id").to_string(),
                    part: "body".to_string(),
                },
                "row" => MenuTarget::Terminal {
                    id: id_opt.expect("terminal id").to_string(),
                    part: "row".to_string(),
                },
                "agent" => MenuTarget::Agent {
                    target: id_opt.expect("agent name").to_string(),
                },
                "group" => MenuTarget::Group { id: id_opt.expect("group id").to_string() },
                _ => MenuTarget::Canvas,
            };
            let menu_val = wall.open_menu(target, at)?;
            let id_part = id_opt.map_or(String::new(), |id| format!(" {id}"));
            Ok(CommandReply::ok(
                format!(
                    "menu on {kind}{id_part} at ({}, {})",
                    fmt_num(at.x),
                    fmt_num(at.y)
                ),
                Some(json!({ "menu": menu_val })),
            ))
        },
    );

    reg(
        router,
        "wall.config",
        "[<knob> [value…|default]]",
        "Read or set the wall's knobs",
        |args, wall| {
            let Some(key) = args.first() else {
                let entries = wall.config_entries();
                let text = entries
                    .iter()
                    .map(|(k, v)| format!("{k} {}", value_display(v)))
                    .collect::<Vec<_>>()
                    .join("\n");
                let map: serde_json::Map<String, Value> = entries.into_iter().collect();
                return Ok(CommandReply {
                    text,
                    data: Some(Value::Object(map)),
                });
            };
            let rest = args.get(1..).unwrap_or(&[]);
            let value_opt = if rest.is_empty() {
                None
            } else {
                Some(rest.join(" "))
            };
            let v = match value_opt.as_deref() {
                None => {
                    let cur = wall.config_get(key)?;
                    wall.config_check(key, &value_display(&cur))?;
                    cur
                }
                Some("default") => {
                    let cur = wall.config_get(key)?;
                    wall.config_check(key, &value_display(&cur))?;
                    wall.config_reset(key)?
                }
                Some(raw) => {
                    let checked = wall.config_check(key, raw)?;
                    wall.config_set(key, checked)?
                }
            };
            Ok(CommandReply::ok(
                format!("{key} {}", value_display(&v)),
                Some(json!({ key: v })),
            ))
        },
    );

    reg(
        router,
        "wall.snap",
        "[toggle|on|off]",
        "Snap moves and resizes to the grid, or not",
        |args, wall| {
            let on = on_off_knob(wall, "snap", args.first())?;
            Ok(CommandReply::ok(
                format!("snap {}", if on { "on" } else { "off" }),
                Some(json!({ "snap": on })),
            ))
        },
    );

    reg(
        router,
        "wall.grid",
        "[toggle|on|off]",
        "Draw the drafting grid on the canvas, or not",
        |args, wall| {
            let on = on_off_knob(wall, "gridShow", args.first())?;
            Ok(CommandReply::ok(
                format!("grid {}", if on { "shown" } else { "hidden" }),
                Some(json!({ "gridShow": on })),
            ))
        },
    );

    reg(
        router,
        "wall.config.find",
        "<words…>",
        "The knobs whose label, key, description or section hold every word",
        |args, wall| {
            let query = args.join(" ");
            let found = wall.config_search(&query);
            let mut out = Vec::new();
            let mut sections_data = Vec::new();
            for g in &found {
                out.push(g.section_title.clone());
                let mut keys = Vec::new();
                for it in &g.items {
                    let cur = wall
                        .config_get(&it.key)
                        .map(|v| value_display(&v))
                        .unwrap_or_default();
                    out.push(format!("  {} {cur}  — {}", it.key, it.label));
                    keys.push(it.key.clone());
                }
                sections_data.push(json!({ "id": g.section_id, "keys": keys }));
            }
            let text = if out.is_empty() {
                format!("(no knob matches '{query}')")
            } else {
                out.join("\n")
            };
            Ok(CommandReply {
                text,
                data: Some(json!({ "sections": sections_data })),
            })
        },
    );

    reg(
        router,
        "wall.settings",
        "[toggle|open|close|left|right|float [x y]|width <px>|size <w> [h]|section [id]]",
        "Open, close, place or size the settings window (width: docked; size: floating; default resets), or show one of its sections",
        |args, wall| {
            if args.first().map(String::as_str) == Some("section") {
                let shown = |wall: &W| -> &'static str {
                    let chosen = wall.panel(PanelKind::Settings).section;
                    SETTINGS_SECTION_IDS
                        .iter()
                        .find(|id| chosen.as_deref() == Some(**id))
                        .or(SETTINGS_SECTION_IDS.first())
                        .copied()
                        .unwrap_or("")
                };
                if let Some(id) = args.get(1) {
                    let Some(known) = SETTINGS_SECTION_IDS.iter().find(|s| *s == id) else {
                        return Err(format!(
                            "no section '{id}' (sections: {})",
                            SETTINGS_SECTION_IDS.join(", ")
                        ));
                    };
                    wall.set_panel(
                        PanelKind::Settings,
                        PanelPatch {
                            section: Some((*known).to_string()),
                            ..PanelPatch::default()
                        },
                    );
                }
                let now = shown(wall);
                return Ok(CommandReply::ok(
                    format!("settings shows {now}"),
                    Some(json!({ "section": now, "panel": wall.panel(PanelKind::Settings) })),
                ));
            }
            place_panel(wall, PanelKind::Settings, "settings panel", args)?;
            let now = wall.panel(PanelKind::Settings);
            let state = placement_words(&now);
            Ok(CommandReply::ok(
                format!("settings {state}"),
                Some(json!({ "panel": now })),
            ))
        },
    );

    reg(
        router,
        "wall.help",
        "[toggle|open|close|left|right|float [x y]|width <px>|size <w> [h]]",
        "Open, close, place or size the help: the wall's keys, gestures and verbs",
        |args, wall| {
            place_panel(wall, PanelKind::Help, "help", args)?;
            let now = wall.panel(PanelKind::Help);
            let state = placement_words(&now);
            Ok(CommandReply::ok(
                format!("help {state}"),
                Some(json!({ "panel": now })),
            ))
        },
    );

    reg(
        router,
        "wall.fleet",
        "[toggle|open|close|left|right|float [x y]|width <px>|size <w> [h]]",
        "Open, close, place or size the docked Fleet panel (Tasks, Decisions, Sessions, Friction, History, Data, Usage)",
        |args, wall| {
            place_panel(wall, PanelKind::Fleet, "fleet panel", args)?;
            let now = wall.panel(PanelKind::Fleet);
            let state = placement_words(&now);
            Ok(CommandReply::ok(
                format!("fleet {state}"),
                Some(json!({ "panel": now })),
            ))
        },
    );

    reg(
        router,
        "wall.settings.collapse",
        "<section> [toggle|on|off]",
        "Mark a settings section folded (kept from the folding panel; the window shows one section at a time)",
        |args, wall| {
            let id = args.first().map_or("undefined", String::as_str);
            if !SETTINGS_SECTION_IDS.contains(&id) {
                return Err(format!(
                    "no section '{id}' (sections: {})",
                    SETTINGS_SECTION_IDS.join(", ")
                ));
            }
            let how = args.get(1).map_or("toggle", String::as_str);
            let mut cur = wall.panel(PanelKind::Settings).collapsed;
            let has = cur.iter().any(|x| x == id);
            let on = match how {
                "toggle" => !has,
                "on" => true,
                "off" => false,
                _ => return Err(format!("collapse takes toggle|on|off, not '{how}'")),
            };
            if on && !has {
                cur.push(id.to_string());
            } else if !on {
                cur.retain(|x| x != id);
            }
            wall.set_panel(
                PanelKind::Settings,
                PanelPatch { collapsed: Some(cur), ..PanelPatch::default() },
            );
            Ok(CommandReply::ok(
                format!("{id} {}", if on { "folded" } else { "unfolded" }),
                Some(json!({ "section": id, "collapsed": on })),
            ))
        },
    );

    reg(
        router,
        "wall.mode",
        "[live [tree]|compiled|finish [tree]|restart|report <text>|failed <text>]",
        "How the wall is running (live under relax, or compiled) and switching between them: live boots a source tree under relax, compiled starts the installed build, finish builds the tree, installs it and starts that, restart starts this wall's mode again",
        |args, wall| {
            use crate::run_mode::ModeSwitch;
            let Some(word) = args.first() else {
                let st = wall.run_mode();
                let data = st.info.as_ref().map(|i| {
                    json!({
                        "mode": i.mode.as_str(),
                        "tree": i.tree,
                        "build": i.build,
                        "log": i.log,
                        "switching": st.switching.as_ref().map(|s| json!({
                            "to": s.to.as_str(), "tree": s.tree, "progress": s.progress,
                        })),
                    })
                });
                return Ok(CommandReply::ok(st.describe(), data));
            };
            let rest = args[1..].join(" ");
            match word.as_str() {
                "report" if !rest.is_empty() => {
                    let to = wall.report_mode_switch(&rest)?;
                    Ok(CommandReply::ok(format!("switching to {}: {rest}", to.as_str()), None))
                }
                "failed" if !rest.is_empty() => match wall.fail_mode_switch(&rest) {
                    Some(to) => Ok(CommandReply::ok(
                        format!("the switch to {} failed, and this wall carries on: {rest}", to.as_str()),
                        None,
                    )),
                    None => Err("no switch is under way".to_string()),
                },
                w => {
                    let to = if w == "restart" {
                        if !rest.is_empty() {
                            return Err("wall.mode restart takes no tree: it boots the one this wall runs".to_string());
                        }
                        wall.run_mode().restart_switch().ok_or_else(|| {
                            "this wall was not told how it was started, so it cannot restart".to_string()
                        })?
                    } else {
                        ModeSwitch::parse(w).ok_or_else(|| {
                            format!("wall.mode takes live|compiled|finish|restart|report|failed, not '{w}'")
                        })?
                    };
                    if to == ModeSwitch::Compiled && !rest.is_empty() {
                        return Err("wall.mode compiled starts the installed build and takes no tree".to_string());
                    }
                    let s = wall.begin_mode_switch(to, (!rest.is_empty()).then_some(rest.as_str()))?;
                    let from = if s.tree.is_empty() { String::new() } else { format!(" from {}", s.tree) };
                    Ok(CommandReply::ok(
                        format!(
                            "switching to {}: {}{from}; this wall stays until the new one is up",
                            to.lands_in().as_str(),
                            to.doing()
                        ),
                        Some(json!({ "to": to.as_str(), "tree": s.tree })),
                    ))
                }
            }
        },
    );

    reg(
        router,
        "wall.graph",
        "[show|hide]",
        "Who is related to whom: every agent and terminal as a node, and the edges between them (spawn: who spawned whom; message: who sent whom messages; link: drawn with wall.graph.link). show or hide draws or hides the edges between terminals",
        |args, wall| {
            match args.first().map(String::as_str) {
                Some(w @ ("show" | "hide")) => {
                    wall.set_graph_shown(w == "show")?;
                    return Ok(CommandReply::ok(
                        format!("the graph's edges are {}", if w == "show" { "shown" } else { "hidden" }),
                        Some(json!({ "shown": w == "show" })),
                    ));
                }
                Some(w) => return Err(format!("wall.graph takes show or hide, not '{w}'")),
                None => {}
            }
            let v = wall.graph_view();
            let shown = wall.graph_shown();
            let mut out = vec![format!(
                "graph {}: {} nodes, {} edges",
                if shown { "shown" } else { "hidden" },
                v.nodes.len(),
                v.edges.len()
            )];
            for n in &v.nodes {
                let mut line = format!("node {} {}", n.id, if n.agent { "agent" } else { "terminal" });
                if n.agent {
                    match &n.terminal {
                        Some(t) => line.push_str(&format!(" on {t}")),
                        None => line.push_str(" (no terminal)"),
                    }
                }
                if let Some(st) = n.status.as_deref().filter(|s| !s.is_empty()) {
                    line.push_str(&format!(" {st}"));
                }
                out.push(line);
            }
            for e in &v.edges {
                let mut line = format!("edge {} {} -> {}", e.kind.as_str(), e.from, e.to);
                if e.kind == crate::graph::EdgeKind::Message {
                    line.push_str(&format!(" x{}", e.count));
                }
                if let Some(at) = &e.last_at {
                    line.push_str(&format!(" last {at}"));
                }
                if let Some(l) = &e.label {
                    line.push_str(&format!(" \"{l}\""));
                }
                if e.from_terminal.is_none() || e.to_terminal.is_none() {
                    line.push_str(" (not drawn: an end has no terminal)");
                }
                out.push(line);
            }
            let data = json!({
                "shown": shown,
                "nodes": v.nodes.iter().map(|n| json!({
                    "id": n.id, "agent": n.agent, "terminal": n.terminal, "status": n.status,
                })).collect::<Vec<_>>(),
                "edges": v.edges.iter().map(|e| json!({
                    "kind": e.kind.as_str(), "from": e.from, "to": e.to, "count": e.count,
                    "label": e.label, "last_at": e.last_at,
                    "from_terminal": e.from_terminal, "to_terminal": e.to_terminal,
                })).collect::<Vec<_>>(),
            });
            Ok(CommandReply::ok(out.join("\n"), Some(data)))
        },
    );

    reg(
        router,
        "wall.graph.message",
        "<from> <to> [text…]",
        "Record that one agent sent another a message (the host records `agent send`s itself): its edge counts it, and the message travels from the sender's terminal to the receiver's and goes",
        |args, wall| {
            let (Some(from), Some(to)) = (args.first(), args.get(1)) else {
                return Err("usage: wall.graph.message <from> <to> [text…]".to_string());
            };
            let text = args[2..].join(" ");
            let (f, t, n) = wall.graph_message(from, to, &text)?;
            Ok(CommandReply::ok(
                format!("{f} -> {t}: {n} message{}", if n == 1 { "" } else { "s" }),
                Some(json!({ "from": f, "to": t, "count": n })),
            ))
        },
    );

    reg(
        router,
        "wall.graph.link",
        "<from> <to> [label…]",
        "Draw an edge of your own between two agents or terminals, with a label (\"reviews\", \"waits on\"); again with a new label relabels it",
        |args, wall| {
            let (Some(from), Some(to)) = (args.first(), args.get(1)) else {
                return Err("usage: wall.graph.link <from> <to> [label…]".to_string());
            };
            let label = args[2..].join(" ");
            let (f, t, new) = wall.graph_link(from, to, &label)?;
            Ok(CommandReply::ok(
                format!("{} {f} -> {t}{}", if new { "linked" } else { "relabelled" }, if label.is_empty() { String::new() } else { format!(" \"{}\"", label.trim()) }),
                Some(json!({ "from": f, "to": t, "new": new })),
            ))
        },
    );

    reg(
        router,
        "wall.graph.unlink",
        "<from> <to>",
        "Remove an edge drawn with wall.graph.link (either way round)",
        |args, wall| {
            let (Some(from), Some(to)) = (args.first(), args.get(1)) else {
                return Err("usage: wall.graph.unlink <from> <to>".to_string());
            };
            if wall.graph_unlink(from, to)? {
                Ok(CommandReply::ok(format!("unlinked {from} and {to}"), None))
            } else {
                Err(format!("no link between {from} and {to}"))
            }
        },
    );

    reg(
        router,
        "wall.graph.clear",
        "[messages|links|all]",
        "Forget the recorded messages, the drawn links, or both (default: all); spawn edges come from the fleet and stay",
        |args, wall| {
            let (m, l) = match args.first().map(String::as_str) {
                None | Some("all") => (true, true),
                Some("messages") => (true, false),
                Some("links") => (false, true),
                Some(w) => return Err(format!("wall.graph.clear takes messages, links or all, not '{w}'")),
            };
            let n = wall.graph_clear(m, l);
            Ok(CommandReply::ok(format!("cleared {n} edge{}", if n == 1 { "" } else { "s" }), Some(json!({ "cleared": n }))))
        },
    );

    register_clip_verbs(router);

    reg(
        router,
        "wall.bus",
        "",
        "The agents the agent bus sees, by host, with their status and the terminal attached to each",
        |_args, wall| {
            let bus = wall.bus_view();
            let Some(local_host) = bus.snapshot_host else {
                return Err(format!("no agents: {}", bus.reason));
            };
            let attached_terms = |a: &BusAgentEntry, is_local: bool| -> Vec<String> {
                let mut seen = BTreeSet::new();
                let mut out = Vec::new();
                for id in wall.terminals_attached_to(&a.target) {
                    if wall.has_terminal(&id) && seen.insert(id.clone()) {
                        out.push(id);
                    }
                }
                if is_local {
                    for id in wall.terminals_attached_to(&a.name) {
                        if wall.has_terminal(&id) && seen.insert(id.clone()) {
                            out.push(id);
                        }
                    }
                    let gx = agent_screen_id(&a.name);
                    if wall.has_terminal(&gx) && seen.insert(gx.clone()) {
                        out.push(gx);
                    }
                }
                out
            };

            let mut out = Vec::new();
            // A list from a feed that is down says so first: it is not live.
            if let Some(stale) = &bus.stale {
                out.push(if bus.reason.is_empty() {
                    format!("{} (the agents feed is down)", stale.label())
                } else {
                    format!("{} (the agents feed is down: {})", stale.label(), bus.reason)
                });
            }
            let mut hosts_json = Vec::new();
            for h in &bus.hosts {
                let is_local = h.host.is_empty() || h.host == local_host;
                out.push(if h.host.is_empty() {
                    "this host".to_string()
                } else {
                    h.host.clone()
                });
                let mut agents_json = Vec::new();
                for a in &h.agents {
                    let on = attached_terms(a, is_local);
                    let word = bus_status_word(a.status.as_deref());
                    let status_str = match &a.end_reason {
                        Some(r) if !r.is_empty() => format!("{word} ({r})"),
                        _ => word.to_string(),
                    };
                    let mut notes = Vec::new();
                    if let Some(d) = &a.detail {
                        if !d.is_empty() {
                            notes.push(d.clone());
                        }
                    }
                    if !bus_attachable(a.attached) {
                        notes.push("no live session".to_string());
                    }
                    if !on.is_empty() {
                        notes.push(format!("on {}", on.join(", ")));
                    }
                    let notes_part = if notes.is_empty() {
                        String::new()
                    } else {
                        format!(" · {}", notes.join(" · "))
                    };
                    out.push(format!("  {} {status_str}{notes_part}", a.target));
                    agents_json.push(json!({
                        "target": a.target,
                        "status": a.status,
                        "attachable": bus_attachable(a.attached),
                        "terminals": on,
                    }));
                }
                hosts_json.push(json!({ "host": h.host, "agents": agents_json }));
            }
            let text = if bus.hosts.is_empty() {
                "(no live agents)".to_string()
            } else {
                out.join("\n")
            };
            let stale_json = bus.stale.as_ref().map(|st| json!({ "sinceMs": st.since_ms, "clock": st.clock }));
            Ok(CommandReply { text, data: Some(json!({ "hosts": hosts_json, "stale": stale_json })) })
        },
    );

    reg(
        router,
        "wall.fleet.open",
        "<tasks|decisions|sessions|friction|practice|history|data|usage> [id]",
        "Open the docked Fleet panel on a tab, optionally selecting an item id",
        |args, wall| {
            let Some(tab_raw) = args.first().filter(|s| !s.is_empty()) else {
                return Err(
                    "wall.fleet.open takes a tab (tasks|decisions|sessions|friction|practice|history|data|usage) and optional id"
                        .into(),
                );
            };
            let Some(tab) = crate::fleet::FleetTab::parse(tab_raw) else {
                return Err(format!(
                    "wall.fleet.open takes tasks|decisions|sessions|friction|practice|history|data|usage, not '{tab_raw}'"
                ));
            };
            if args.len() > 2 {
                return Err("wall.fleet.open takes at most two arguments: <tab> [id]".into());
            }
            let selected = args.get(1).map(String::as_str).filter(|s| !s.is_empty());
            let state = wall.fleet_open(tab, selected);
            let text = match &state.selected {
                Some(id) => format!("fleet: {} {id}", state.tab.as_str()),
                None => format!("fleet: {}", state.tab.as_str()),
            };
            Ok(CommandReply {
                text,
                data: Some(json!({
                    "open": state.open,
                    "tab": state.tab.as_str(),
                    "selected": state.selected,
                })),
            })
        },
    );

    reg(
        router,
        "wall.fleet.close",
        "",
        "Close the docked Fleet panel",
        |args, wall| {
            if !args.is_empty() {
                return Err("wall.fleet.close takes no arguments".into());
            }
            let state = wall.fleet_close();
            Ok(CommandReply {
                text: "fleet: closed".to_string(),
                data: Some(json!({
                    "open": state.open,
                    "tab": state.tab.as_str(),
                    "selected": state.selected,
                })),
            })
        },
    );

    for (verb_name, usage, desc) in [
        (
            "wall.agent.approve",
            "<name[@host]> [--expect <tool>]",
            "Approve an agent's waiting permission prompt (optionally guarding the expected tool)",
        ),
        (
            "wall.agent.deny",
            "<name[@host]> [--expect <tool>]",
            "Deny an agent's waiting permission prompt (optionally guarding the expected tool)",
        ),
        (
            "wall.agent.resume",
            "<name[@host]>",
            "Resume an ended claude/agy agent in place",
        ),
        (
            "wall.agent.revive",
            "<name[@host]>",
            "Revive a local ended claude/agy agent on its conversation",
        ),
        (
            "wall.agent.cleanup",
            "<name[@host]>",
            "Stop and clean up a local agent (CLI/wallctl runs directly; UI confirms first)",
        ),
    ] {
        reg(router, verb_name, usage, desc, move |args, _wall| {
            let valid_len = if matches!(verb_name, "wall.agent.approve" | "wall.agent.deny") {
                matches!(args.len(), 1..=3)
            } else {
                args.len() == 1
            };
            let Some(target) = args
                .first()
                .filter(|s| valid_len && crate::bus::is_bus_target(s))
            else {
                return Err(format!("usage: {verb_name} {usage}"));
            };
            Err(format!(
                "{verb_name} {target}: requires the wall's live agent host"
            ))
        });
    }

    reg(
        router,
        "wall.task.claim",
        "<id> [--as <owner>]",
        "Claim an open fleet task (optionally as another owner)",
        |args, _wall| {
            let Some(id) = args
                .first()
                .filter(|s| !s.is_empty() && !s.starts_with('-'))
            else {
                return Err("usage: wall.task.claim <id> [--as <owner>]".into());
            };
            Err(format!(
                "wall.task.claim {id}: requires the wall's live agent host"
            ))
        },
    );

    reg(
        router,
        "wall.task.update",
        "<id> [--state <state>|--release|--unblock|--block <reason>] [--note <note>]",
        "Update a fleet task's state, ownership, or block reason (CLI/wallctl runs directly; UI confirms cancellation)",
        |args, _wall| {
            let Some(id) = args
                .first()
                .filter(|s| !s.is_empty() && !s.starts_with('-'))
            else {
                return Err(
                    "usage: wall.task.update <id> [--state <state>|--release|--unblock|--block <reason>] [--note <note>]"
                        .into(),
                );
            };
            Err(format!(
                "wall.task.update {id}: requires the wall's live agent host"
            ))
        },
    );

    reg(
        router,
        "wall.task.done",
        "<id> [--note <note>]",
        "Mark a fleet task done",
        |args, _wall| {
            let Some(id) = args
                .first()
                .filter(|s| !s.is_empty() && !s.starts_with('-'))
            else {
                return Err("usage: wall.task.done <id> [--note <note>]".into());
            };
            Err(format!(
                "wall.task.done {id}: requires the wall's live agent host"
            ))
        },
    );

    reg(
        router,
        "wall.decision.answer",
        "<id> [--option <key>] -- <verbatim text...>",
        "Stage an exact `agent decide answer` command in a clean display terminal for direct person proof (options before `--`, verbatim text after `--`)",
        |args, _wall| {
            let Some(id) = args.first().filter(|s| !s.is_empty() && !s.starts_with('-')) else {
                return Err("usage: wall.decision.answer <id> [--option <key>] -- <verbatim text...>".into());
            };
            Err(format!(
                "wall.decision.answer {id}: requires the wall's live agent host"
            ))
        },
    );

    reg(
        router,
        "wall.friction.resolve",
        "<id> [--] <note...>",
        "Resolve an open friction item on this host with a note (CLI/wallctl runs directly; UI confirms linked entries)",
        |args, _wall| {
            let Some(id) = args
                .first()
                .filter(|s| s.parse::<u64>().ok().is_some_and(|n| n > 0))
            else {
                return Err("usage: wall.friction.resolve <id> [--] <note...>".into());
            };
            if args.len() < 2 {
                return Err("usage: wall.friction.resolve <id> [--] <note...>".into());
            }
            Err(format!(
                "wall.friction.resolve {id}: requires the wall's live agent host"
            ))
        },
    );

    reg(
        router,
        "wall.agent.new",
        "<name> harness=<h> [host=H] [model=M] [effort=E] [dir=D] [task=T] [at=X,Y | beside=ID] [-- message…]",
        "Start an agent through the bus and land its terminal at a world point or beside a terminal (from the wall's menus and palette only: it starts as the person at the wall)",
        |args, wall| {
            let request = crate::new_agent::NewAgentRequest::parse(args)?;
            let name = request.name.clone();
            let data = wall.agent_new(request)?;
            Ok(CommandReply::ok(format!("starting {name}"), Some(data)))
        },
    );

    reg(
        router,
        "wall.agent.form",
        "open <x> <y> | open beside <id> [dir] | set <field> [value…] | start",
        "The new-agent form in the open menu: open it, change a field (name, host, harness, model, dir, task, message), or start the agent",
        |args, wall| {
            let usage = "usage: wall.agent.form open <x> <y> | open beside <id> [dir] | set <field> [value…] | start";
            match args.first().map(String::as_str) {
                Some("open") => {
                    let place = match args.get(1).map(String::as_str) {
                        Some("beside") => {
                            let id = args.get(2).filter(|s| !s.is_empty()).ok_or(usage)?;
                            crate::new_agent::AgentPlace::Beside(id.clone())
                        }
                        Some(x) => {
                            let y = args.get(2).ok_or(usage)?;
                            let (Ok(x), Ok(y)) = (x.parse::<f64>(), y.parse::<f64>()) else {
                                return Err(usage.into());
                            };
                            if !(x.is_finite() && y.is_finite()) {
                                return Err(usage.into());
                            }
                            crate::new_agent::AgentPlace::At(Point::new(x, y))
                        }
                        None => return Err(usage.into()),
                    };
                    let dir = match place {
                        crate::new_agent::AgentPlace::Beside(_) => args.get(3).cloned(),
                        _ => None,
                    };
                    let data = wall.agent_form_open(place, dir)?;
                    Ok(CommandReply::ok("new agent", Some(data)))
                }
                Some("set") => {
                    let field = args
                        .get(1)
                        .and_then(|f| crate::new_agent::FormField::parse(f))
                        .ok_or("set takes name, host, harness, model, dir, task or message")?;
                    let value = args.get(2..).map(|rest| rest.join(" ")).unwrap_or_default();
                    let data = wall.agent_form_set(field, &value)?;
                    Ok(CommandReply::ok(format!("{} set", field.word()), Some(data)))
                }
                Some("start") => {
                    let data = wall.agent_form_start()?;
                    Ok(CommandReply::ok("starting", Some(data)))
                }
                _ => Err(usage.into()),
            }
        },
    );

    const CONFIRM_USAGE: &str = "usage: wall.view.confirm cleanup <name[@host]> | cancel <task> \
         | answer <decision> | untrack <host>/<session> | resolve <host>/<number> | prune <days> \
         | save <practice path> | accept <proposal> | decline <proposal> | close";
    reg(
        router,
        "wall.view",
        "[open|toggle] <view> | close | width <px>|default",
        "Open a view of the shell's side panel (the activity bar's: wall, agents, tasks, \
         decisions, sessions, friction, practice, history, data, usage), toggle it, close the \
         panel, or set its width",
        |args, wall| {
            use crate::views::{ShellCmd, ShellView, PANEL_MAX_WIDTH, PANEL_MIN_WIDTH};
            let view = |w: Option<&String>| {
                w.and_then(|w| ShellView::parse(w)).ok_or_else(|| {
                    let names: Vec<&str> = ShellView::ALL.iter().map(|v| v.as_str()).collect();
                    format!("name a view: {}", names.join(", "))
                })
            };
            let cmd = match args.first().map(String::as_str) {
                Some("close") => ShellCmd::Close,
                Some("width") => match args.get(1).map(String::as_str) {
                    Some("default") => ShellCmd::Width(None),
                    Some(px) => {
                        let w = px
                            .parse::<f64>()
                            .ok()
                            .filter(|w| w.is_finite())
                            .ok_or_else(|| format!("width takes px or default, not '{px}'"))?;
                        let (lo, hi) = (f64::from(PANEL_MIN_WIDTH), f64::from(PANEL_MAX_WIDTH));
                        if !(lo..=hi).contains(&w) {
                            return Err(format!("the panel is {lo}..={hi} px wide, not {w}"));
                        }
                        ShellCmd::Width(Some(w.round() as u32))
                    }
                    None => return Err("width takes px or default".to_owned()),
                },
                Some("open") => ShellCmd::Open(view(args.get(1))?),
                Some("toggle") => ShellCmd::Toggle(view(args.get(1))?),
                _ => ShellCmd::Open(view(args.first())?),
            };
            let data = wall.shell_cmd(cmd)?;
            Ok(CommandReply::ok("view", Some(data)))
        },
    );

    reg(
        router,
        "wall.view.agent",
        "<name[@host]>",
        "Open an agent's detail page in the shell's side panel",
        |args, wall| {
            let target = args
                .first()
                .filter(|s| !s.is_empty())
                .ok_or("name an agent")?;
            let data = wall.shell_cmd(crate::views::ShellCmd::Agent(target.clone()))?;
            Ok(CommandReply::ok("view", Some(data)))
        },
    );

    for (name, view, what, usage) in [
        (
            "wall.view.task",
            crate::views::ShellView::Tasks,
            "a task",
            "<id>",
        ),
        (
            "wall.view.decision",
            crate::views::ShellView::Decisions,
            "a decision",
            "<id>",
        ),
        (
            "wall.view.session",
            crate::views::ShellView::Sessions,
            "a session",
            "<host>/<harness>:<id>",
        ),
        (
            "wall.view.friction",
            crate::views::ShellView::Friction,
            "a friction record",
            "<host>/<number>",
        ),
        (
            "wall.view.data",
            crate::views::ShellView::Data,
            "the Data view's page",
            "keep",
        ),
        (
            "wall.view.practice",
            crate::views::ShellView::Practice,
            "a practice file or proposal",
            "<item>",
        ),
    ] {
        reg(
            router,
            name,
            usage,
            &format!("Open {what}'s detail page in the shell's side panel"),
            move |args, wall| {
                let id = args
                    .first()
                    .filter(|s| !s.is_empty())
                    .ok_or_else(|| format!("name {what}"))?;
                let data = wall.shell_cmd(crate::views::ShellCmd::Item(view, id.clone()))?;
                Ok(CommandReply::ok("view", Some(data)))
            },
        );
    }

    reg(
        router,
        "wall.view.list",
        "open|all",
        "List only the open tasks and decisions, or the closed and answered too",
        |args, wall| {
            let all = match args.first().map(String::as_str) {
                Some("open") => false,
                Some("all") => true,
                _ => return Err("usage: wall.view.list open|all".into()),
            };
            let data = wall.shell_cmd(crate::views::ShellCmd::ShowClosed(all))?;
            Ok(CommandReply::ok("view", Some(data)))
        },
    );

    reg(
        router,
        "wall.view.answer",
        "option <decision> <key> | text <decision> [text…]",
        "Draft a person's answer to a decision: choose (or unchoose) an option, or set its words",
        |args, wall| {
            use crate::views::ShellCmd;
            let usage = "usage: wall.view.answer option <decision> <key> | text <decision> [text…]";
            let decision = args.get(1).filter(|s| !s.is_empty()).ok_or(usage)?.clone();
            let cmd = match args.first().map(String::as_str) {
                Some("option") => ShellCmd::AnswerOption {
                    decision,
                    key: args.get(2).filter(|s| !s.is_empty()).ok_or(usage)?.clone(),
                },
                Some("text") => ShellCmd::AnswerText {
                    decision,
                    text: args[2..].join(" "),
                },
                _ => return Err(usage.into()),
            };
            let data = wall.shell_cmd(cmd)?;
            Ok(CommandReply::ok("view", Some(data)))
        },
    );

    reg(
        router,
        "wall.view.note",
        "<item> [text…]",
        "Draft a person's note for an item in the shell (a friction record's resolution)",
        |args, wall| {
            let item = args
                .first()
                .filter(|s| !s.is_empty())
                .ok_or("usage: wall.view.note <item> [text…]")?
                .clone();
            let text = args[1..].join(" ");
            let data = wall.shell_cmd(crate::views::ShellCmd::Note { item, text })?;
            Ok(CommandReply::ok("view", Some(data)))
        },
    );

    const PRACTICE_EDIT_DRAFT_USAGE: &str = "usage: wall.view.practice.edit start <path> <blob> \
         <proposal|0> <why> <content…> | text <path> [text…] | why <path> [text…] \
         | reload <path> <blob> <content…> | keep <path> <blob> | discard";
    reg(
        router,
        "wall.view.practice.edit",
        "start <path> <blob> <proposal|0> <why> <content…> | text <path> [text…] | why <path> [text…] | reload <path> <blob> <content…> | keep <path> <blob> | discard",
        "Draft an edit of a practice file in the shell: start it from the file's content, set its text or why, reload it from the file as it now is, keep it over that, or discard it",
        |args, wall| {
            use crate::views::{PracticeCmd, ShellCmd};
            let usage = || PRACTICE_EDIT_DRAFT_USAGE.to_owned();
            let arg = |i: usize| args.get(i).filter(|s| !s.is_empty()).cloned().ok_or_else(usage);
            let rest = |i: usize| args.get(i..).map(|r| r.join(" ")).unwrap_or_default();
            let cmd = match args.first().map(String::as_str) {
                Some("start") => PracticeCmd::Edit {
                    path: arg(1)?,
                    base: arg(2)?,
                    proposal: arg(3)?.parse::<i64>().ok().filter(|n| *n >= 0).ok_or_else(usage)?,
                    why: args.get(4).cloned().ok_or_else(usage)?,
                    text: rest(5),
                },
                Some("text") => PracticeCmd::Text { path: arg(1)?, text: rest(2) },
                Some("why") => PracticeCmd::Why { path: arg(1)?, text: rest(2) },
                Some("reload") => PracticeCmd::Reload { path: arg(1)?, base: arg(2)?, text: rest(3) },
                Some("keep") => PracticeCmd::Keep { path: arg(1)?, base: arg(2)? },
                Some("discard") => PracticeCmd::Discard,
                _ => return Err(usage()),
            };
            let data = wall.shell_cmd(ShellCmd::Practice(cmd))?;
            Ok(CommandReply::ok("view", Some(data)))
        },
    );

    reg(
        router,
        "wall.view.practice.propose",
        "open <path> | what <path> [text…] | why <path> [text…] | close",
        "Draft a proposal for a practice file in the shell: start one, set what it changes or why, or close it",
        |args, wall| {
            use crate::views::{PracticeCmd, ShellCmd};
            let usage = "usage: wall.view.practice.propose open <path> | what <path> [text…] | why <path> [text…] | close";
            let path = || args.get(1).filter(|s| !s.is_empty()).cloned().ok_or(usage);
            let rest = || args.get(2..).map(|r| r.join(" ")).unwrap_or_default();
            let cmd = match args.first().map(String::as_str) {
                Some("open") => PracticeCmd::Propose(path()?),
                Some("what") => PracticeCmd::ProposeWhat { path: path()?, text: rest() },
                Some("why") => PracticeCmd::ProposeWhy { path: path()?, text: rest() },
                Some("close") => PracticeCmd::ProposeClose,
                _ => return Err(usage.into()),
            };
            let data = wall.shell_cmd(ShellCmd::Practice(cmd))?;
            Ok(CommandReply::ok("view", Some(data)))
        },
    );

    reg(
        router,
        "wall.view.back",
        "",
        "Back from a detail page to its list",
        |_args, wall| {
            let data = wall.shell_cmd(crate::views::ShellCmd::Back)?;
            Ok(CommandReply::ok("view", Some(data)))
        },
    );

    reg(
        router,
        "wall.view.sort",
        "attention|order",
        "Order the Agents view: what needs you first, or by host and name",
        |args, wall| {
            use crate::views::AgentSort;
            let sort = match args.first().map(String::as_str) {
                Some("attention") => AgentSort::Attention,
                Some("order") => AgentSort::Order,
                _ => return Err("sort by attention or order".into()),
            };
            let data = wall.shell_cmd(crate::views::ShellCmd::Sort(sort))?;
            Ok(CommandReply::ok("view", Some(data)))
        },
    );

    reg(
        router,
        "wall.view.fold",
        "<section>",
        "Fold or unfold a section of the shell's list",
        |args, wall| {
            let id = args
                .first()
                .filter(|s| !s.is_empty())
                .ok_or("name a section")?;
            let data = wall.shell_cmd(crate::views::ShellCmd::Fold(id.clone()))?;
            Ok(CommandReply::ok("view", Some(data)))
        },
    );

    reg(
        router,
        "wall.view.confirm",
        "cleanup <name[@host]> | cancel <task> | answer <decision> | untrack <host>/<session> | resolve <host>/<number> | prune <days> | save <practice path> | accept <proposal> | decline <proposal> | close",
        "Ask a person to confirm cleaning up an agent, cancelling a task, staging an answer, untracking a session, resolving linked friction, saving a practice file or accepting or declining a practice proposal (a dialog), or close the dialog",
        |args, wall| {
            use crate::views::{Confirm, ShellCmd};
            let cmd = match (args.first().map(String::as_str), args.get(1)) {
                (Some(what), Some(target)) if !target.is_empty() => match what {
                    "cleanup" => ShellCmd::Confirm(Confirm::Cleanup(target.clone())),
                    "cancel" => ShellCmd::Confirm(Confirm::Cancel(target.clone())),
                    "answer" => ShellCmd::Confirm(Confirm::Answer(target.clone())),
                    "untrack" => ShellCmd::Confirm(Confirm::Untrack(target.clone())),
                    "resolve" => ShellCmd::Confirm(Confirm::Resolve(target.clone())),
                    "prune" => ShellCmd::Confirm(Confirm::Prune(
                        target
                            .parse::<u32>()
                            .ok()
                            .filter(|d| *d > 0)
                            .ok_or("prune takes the days, a whole number above zero")?,
                    )),
                    "save" => ShellCmd::Confirm(Confirm::PracticeSave(target.clone())),
                    "accept" | "decline" => {
                        let id = target
                            .parse::<i64>()
                            .ok()
                            .filter(|id| *id > 0)
                            .ok_or("a proposal is named by its number")?;
                        ShellCmd::Confirm(if what == "accept" {
                            Confirm::PracticeAccept(id)
                        } else {
                            Confirm::PracticeDecline(id)
                        })
                    }
                    _ => return Err(CONFIRM_USAGE.into()),
                },
                (Some("close"), _) => ShellCmd::Dismiss,
                _ => return Err(CONFIRM_USAGE.into()),
            };
            let data = wall.shell_cmd(cmd)?;
            Ok(CommandReply::ok("view", Some(data)))
        },
    );

    reg(
        router,
        "wall.view.rail",
        "[toggle|wide|narrow]",
        "Show each view's name beside its icon in the activity bar (wide), icons only (narrow), or toggle",
        |args, wall| {
            let wide = match args.first().map(String::as_str) {
                None | Some("toggle") => None,
                Some("wide") => Some(true),
                Some("narrow") => Some(false),
                Some(other) => return Err(format!("wall.view.rail takes toggle, wide or narrow, not '{other}'")),
            };
            let data = wall.shell_cmd(crate::views::ShellCmd::Rail(wide))?;
            Ok(CommandReply::ok("view", Some(data)))
        },
    );

    reg(
        router,
        "wall.view.filter",
        "[text…]",
        "Filter the shell's list (no text: show everything)",
        |args, wall| {
            let data = wall.shell_cmd(crate::views::ShellCmd::Filter(args.join(" ")))?;
            Ok(CommandReply::ok("view", Some(data)))
        },
    );

    reg(
        router,
        "wall.kit",
        "[list|detail|modal|close]",
        "Show the UI kit's gallery over the canvas (every primitive, with sample data), or close it",
        |args, wall| {
            let page = match args.first().map(String::as_str) {
                None => Some("list".to_owned()),
                Some("close" | "off") => None,
                Some(p @ ("list" | "detail" | "modal")) => Some(p.to_owned()),
                Some(other) => {
                    return Err(format!("wall.kit shows list, detail or modal, or close; not '{other}'"));
                }
            };
            let data = wall.set_kit_gallery(page)?;
            Ok(CommandReply::ok("kit", Some(data)))
        },
    );

    reg(
        router,
        "wall.practice.edit",
        "<path> --base <blob> --why <text> [--proposal <id>] -- <content...>",
        "Save a practice store file: one commit on the store host with a CHANGELOG line (a person on the store host only)",
        |args, _wall| {
            let Some(path) = args.first().filter(|s| !s.is_empty() && !s.starts_with('-')) else {
                return Err(PRACTICE_EDIT_USAGE.into());
            };
            if !args.iter().any(|a| a == "--") {
                return Err(PRACTICE_EDIT_USAGE.into());
            }
            Err(format!(
                "wall.practice.edit {path}: requires the wall's live agent host"
            ))
        },
    );

    reg(
        router,
        "wall.practice.propose",
        "<path> --why <text> [--base <blob>] -- <what...>",
        "Propose a change to a practice store file (it joins the Practice tab's proposals)",
        |args, _wall| {
            let Some(path) = args
                .first()
                .filter(|s| !s.is_empty() && !s.starts_with('-'))
            else {
                return Err(PRACTICE_PROPOSE_USAGE.into());
            };
            Err(format!(
                "wall.practice.propose {path}: requires the wall's live agent host"
            ))
        },
    );

    reg(
        router,
        "wall.practice.answer",
        "<id> <accept|decline|comment|withdraw> [--] <note...>",
        "Answer a practice proposal: accept (applies its patch in one commit), decline, comment or withdraw",
        |args, _wall| {
            let Some(id) = args
                .first()
                .filter(|s| s.parse::<u64>().ok().is_some_and(|n| n > 0))
            else {
                return Err(PRACTICE_ANSWER_USAGE.into());
            };
            if !args
                .get(1)
                .is_some_and(|a| PRACTICE_ANSWER_ACTIONS.contains(&a.as_str()))
            {
                return Err(PRACTICE_ANSWER_USAGE.into());
            }
            Err(format!(
                "wall.practice.answer {id}: requires the wall's live agent host"
            ))
        },
    );

    reg(
        router,
        "wall.fleet.backup",
        "",
        "Back up this host's agent store (the bus's local `manage_backup`; wallctl waits for the action with no client timeout; closing the wall leaves a running action to finish and wallctl sees the connection close)",
        |args, _wall| {
            if !args.is_empty() {
                return Err("wall.fleet.backup takes no arguments".into());
            }
            Err("wall.fleet.backup: requires the wall's live agent host".into())
        },
    );

    reg(
        router,
        "wall.fleet.prune",
        "<days> [--dry-run]",
        "Prune this host's agent data older than <days> days (CLI/wallctl runs directly and waits for the action with no client timeout; closing the wall leaves a running action to finish and wallctl sees the connection close; UI runs --dry-run and confirms first)",
        |args, _wall| {
            let mut days: Option<u32> = None;
            let mut bad = false;
            for a in args {
                if matches!(a.as_str(), "--dry-run" | "--preview") {
                    continue;
                }
                if days.is_none() {
                    if let Ok(d) = a.parse::<u32>() {
                        if d > 0 {
                            days = Some(d);
                            continue;
                        }
                    }
                }
                bad = true;
                break;
            }
            let Some(days) = days.filter(|_| !bad) else {
                return Err("usage: wall.fleet.prune <days> [--dry-run]".into());
            };
            Err(format!(
                "wall.fleet.prune {days}: requires the wall's live agent host"
            ))
        },
    );

    reg(
        router,
        "wall.fleet.untrack",
        "[--force] <harness:session_id...>",
        "Stop tracking one or more local harness sessions (CLI/wallctl runs directly; UI confirms first)",
        |args, _wall| {
            if args.is_empty() {
                return Err("usage: wall.fleet.untrack [--force] <harness:session_id...>".into());
            }
            Err("wall.fleet.untrack: requires the wall's live agent host".into())
        },
    );

    reg(
        router,
        "wall.fleet.track",
        "<harness:session_id...>",
        "Resume tracking one or more untracked local harness sessions",
        |args, _wall| {
            if args.is_empty() {
                return Err("usage: wall.fleet.track <harness:session_id...>".into());
            }
            Err("wall.fleet.track: requires the wall's live agent host".into())
        },
    );

    reg(
        router,
        "wall.fleet.tasks",
        "",
        "List fleet tasks from the latest agent snapshot",
        |args, wall| {
            if !args.is_empty() {
                return Err("wall.fleet.tasks takes no arguments".into());
            }
            let work = wall.fleet_work();
            let text = if !work.known {
                "(no tasks loaded yet)".to_string()
            } else {
                let mut lines = Vec::new();
                if work.stale {
                    lines.push("(stale: tasks feed is down or errored)".to_string());
                }
                if work.tasks.is_empty() {
                    lines.push("(no tasks)".to_string());
                } else {
                    for t in &work.tasks {
                        let owner = if t.owner.is_empty() {
                            "-"
                        } else {
                            t.owner.as_str()
                        };
                        let mut suffix = Vec::new();
                        if !t.source.is_empty() {
                            suffix.push(t.source.as_str());
                        }
                        if t.blocked_by_decision {
                            suffix.push("blocked-by-decision");
                        }
                        if !t.blocked_reason.is_empty() {
                            suffix.push(t.blocked_reason.as_str());
                        }
                        let tail = if suffix.is_empty() {
                            String::new()
                        } else {
                            format!(" · {}", suffix.join(" · "))
                        };
                        lines.push(format!(
                            "{}  [{}]  p{}  {}  {}{tail}",
                            t.id, t.state, t.priority, owner, t.title
                        ));
                    }
                }
                lines.join("\n")
            };
            Ok(CommandReply {
                text,
                data: Some(json!({
                    "tasksHost": work.tasks_host,
                    "known": work.known,
                    "stale": work.stale,
                    "tasks": work.tasks,
                })),
            })
        },
    );

    reg(
        router,
        "wall.fleet.decisions",
        "",
        "List fleet decisions from the latest agent snapshot",
        |args, wall| {
            if !args.is_empty() {
                return Err("wall.fleet.decisions takes no arguments".into());
            }
            let work = wall.fleet_work();
            let text = if !work.known {
                "(no decisions loaded yet)".to_string()
            } else {
                let mut lines = Vec::new();
                if work.stale {
                    lines.push("(stale: decisions feed is down or errored)".to_string());
                }
                if work.decisions.is_empty() {
                    lines.push("(no decisions)".to_string());
                } else {
                    for d in &work.decisions {
                        let task = if d.item_id.is_empty() {
                            "-"
                        } else {
                            d.item_id.as_str()
                        };
                        let block = if d.blocking {
                            "blocking"
                        } else {
                            "non-blocking"
                        };
                        lines.push(format!(
                            "{}  [{}]  {}  {}  {}  {}",
                            d.id, d.status, d.kind, block, task, d.question
                        ));
                    }
                }
                lines.join("\n")
            };
            Ok(CommandReply {
                text,
                data: Some(json!({
                    "tasksHost": work.tasks_host,
                    "known": work.known,
                    "stale": work.stale,
                    "decisions": work.decisions,
                })),
            })
        },
    );

    reg(
        router,
        "wall.attach",
        "<name[@host]> [view]",
        "Attach to an agent: reveal its terminal, else attach directly to its local termd session (or ssh on another host); `view` opens its Agent View too",
        |args, wall| {
            let Some(target) = args.first().filter(|s| !s.is_empty()) else {
                return Err(
                    "name an agent: name, or name@host for one on another host".into(),
                );
            };
            let with_view = match args.get(1).map(String::as_str) {
                None => false,
                Some("view") => true,
                Some(other) => {
                    return Err(format!("attach takes an agent, then `view` or nothing, not '{other}'"));
                }
            };
            let attached = if with_view {
                wall.attach_agent_with_view(target)
            } else {
                wall.attach_agent(target)
            };
            let outcome = match attached {
                Ok(o) => o,
                Err(e) => {
                    wall.notify(&format!("attach: {e}"));
                    return Err(e);
                }
            };
            let view = if with_view { ", with its agent view" } else { "" };
            let msg = if outcome.existing {
                format!("revealed {}, attached to {target}{view}", outcome.id)
            } else {
                format!("{} attaches to {target}{view}", outcome.id)
            };
            Ok(CommandReply::ok(
                msg,
                Some(json!({
                    "id": outcome.id,
                    "target": target,
                    "existing": outcome.existing,
                })),
            ))
        },
    );

    reg(
        router,
        "wall.agent",
        "[id] [toggle|open|close|right|left|top|bottom]",
        "Open, close or place a terminal's Agent View transcript companion (default: the focused terminal)",
        |args, wall| {
            let first = args.first().map(String::as_str);
            let second = args.get(1).map(String::as_str);
            let (id_opt, how) = match first {
                None | Some("") => (wall.focused_id(), "toggle"),
                Some(f) if AGENT_MODES.contains(&f) && !wall.has_terminal(f) => {
                    (wall.focused_id(), f)
                }
                Some(f) => (Some(f.to_string()), second.unwrap_or("toggle")),
            };
            let Some(id) = id_opt else {
                return Err("no terminal named, and none is focused".into());
            };
            let r = wall.agent_set_open(&id, how)?;
            let pair = if let Some(sess) = &r.session {
                format!(" · session {sess}")
            } else if let Some(miss) = &r.missing {
                format!(" · no agent found: {miss}")
            } else {
                String::new()
            };
            let state = if r.open {
                format!("open ({}){pair}", r.side)
            } else {
                "closed".to_string()
            };
            Ok(CommandReply::ok(
                format!("agent view on {id}: {state}"),
                Some(json!({
                    "id": id,
                    "open": r.open,
                    "side": r.side,
                    "session": r.session,
                    "missing": r.missing,
                })),
            ))
        },
    );

    reg(
        router,
        "wall.agent.side",
        "<id> <right|left|top|bottom>",
        "Attach a terminal's Agent View to right, left, top or bottom",
        |args, wall| {
            let first_slice = &args[..args.len().min(1)];
            let ids = terminal_ids(wall, first_slice, 1)?;
            let id = &ids[0];
            let side = args.get(1).map_or("", String::as_str);
            if !AGENT_SIDES.contains(&side) {
                return Err(format!(
                    "side takes right, left, top or bottom, not '{side}'"
                ));
            }
            let r = wall.agent_set_side(id, side)?;
            Ok(CommandReply::ok(
                format!("agent view on {id}: {}", r.side),
                Some(json!({ "id": id, "side": r.side })),
            ))
        },
    );

    reg(
        router,
        "wall.agent.filter",
        "<id> <reset|all|only|on|off|toggle> [category…]",
        "Filter visible event categories in a terminal's Agent View (e.g. only tools, only read image, reset)",
        |args, wall| {
            let first_slice = &args[..args.len().min(1)];
            let ids = terminal_ids(wall, first_slice, 1)?;
            let id = &ids[0];
            let raw_mode = args
                .get(1)
                .map(|s| s.as_str())
                .filter(|s| !s.is_empty())
                .unwrap_or("reset")
                .to_lowercase();
            let mode = if raw_mode == "all" {
                "reset"
            } else {
                raw_mode.as_str()
            };
            let cats = args.get(2..).unwrap_or(&[]);
            let r = wall.agent_set_filter(id, mode, cats)?;
            Ok(CommandReply::ok(
                format!("agent view filter on {id} updated"),
                Some(r),
            ))
        },
    );

    reg(
        router,
        "wall.agent.expand",
        "<id> [all|<category…>]",
        "Expand all visible events or a category subset (e.g. tools, reads, read, image, edit, run, think, say)",
        |args, wall| {
            let first_slice = &args[..args.len().min(1)];
            let ids = terminal_ids(wall, first_slice, 1)?;
            let id = &ids[0];
            let cats = args.get(1..).unwrap_or(&[]);
            let r = wall.agent_set_bulk_expanded(id, true, cats)?;
            Ok(CommandReply::ok(
                format!("expanded {} event(s) on {id}", r.changed),
                Some(json!(r)),
            ))
        },
    );

    reg(
        router,
        "wall.agent.collapse",
        "<id> [all|<category…>]",
        "Collapse all expanded events or a category subset",
        |args, wall| {
            let first_slice = &args[..args.len().min(1)];
            let ids = terminal_ids(wall, first_slice, 1)?;
            let id = &ids[0];
            let cats = args.get(1..).unwrap_or(&[]);
            let r = wall.agent_set_bulk_expanded(id, false, cats)?;
            Ok(CommandReply::ok(
                format!("collapsed {} event(s) on {id}", r.changed),
                Some(json!(r)),
            ))
        },
    );

    reg(
        router,
        "wall.agent.show",
        "<id> <eventId> [toggle|on|off|full]",
        "Expand or collapse a single event row (`full` shows uncapped file/output lines)",
        |args, wall| {
            let first_slice = &args[..args.len().min(1)];
            let ids = terminal_ids(wall, first_slice, 1)?;
            let id = &ids[0];
            let event_id = args.get(1).map_or("", String::as_str);
            let how = args.get(2).map_or("toggle", String::as_str);
            if how == "full" {
                wall.agent_toggle_event(id, event_id, "on")?;
                wall.agent_show_full_body(id, event_id)?;
                return Ok(CommandReply::ok(
                    format!("expanded full body of {event_id} on {id}"),
                    Some(json!({
                        "id": id,
                        "eventId": event_id,
                        "expanded": true,
                        "full": true,
                    })),
                ));
            }
            if !matches!(how, "toggle" | "on" | "off") {
                return Err(format!("show takes toggle|on|off|full, not '{how}'"));
            }
            let r = wall.agent_toggle_event(id, event_id, how)?;
            let word = if r.expanded { "expanded" } else { "collapsed" };
            Ok(CommandReply::ok(
                format!("{word} {event_id} on {id}"),
                Some(json!(r)),
            ))
        },
    );

    reg(
        router,
        "wall.agent.jump",
        "<id> [<eventId>|live]",
        "Jump the attached terminal's scrollback view to where an event occurred (or `live` for offset 0)",
        |args, wall| {
            let first_slice = &args[..args.len().min(1)];
            let ids = terminal_ids(wall, first_slice, 1)?;
            let id = &ids[0];
            let target = args.get(1).map_or("live", String::as_str);
            let r = wall.agent_jump(id, target)?;
            let msg = if r.live {
                format!("{id} scrolled to live")
            } else {
                format!("{id} jumped to {} (offset {})", r.event_id, r.offset)
            };
            Ok(CommandReply::ok(msg, Some(json!(r))))
        },
    );

    reg(
        router,
        "wall.palette",
        "[toggle|open|close|size <w> [h]]",
        "Open, close or toggle the command palette, or size it (size default resets)",
        |args, wall| {
            let how = args.first().map_or("toggle", String::as_str);
            if how == "size" {
                let mut size = wall.palette_size();
                size_words(&mut size, &PALETTE_LIMITS, "palette", args)?;
                wall.set_palette_size(size);
                let words = match (size.float_width, size.float_height) {
                    (Some(w), Some(h)) => format!("{w} x {h}"),
                    (Some(w), None) => format!("{w} px wide"),
                    (None, Some(h)) => format!("{h} px tall"),
                    (None, None) => "its own size".to_string(),
                };
                return Ok(CommandReply::ok(
                    format!("palette {words}"),
                    Some(json!({ "size": size })),
                ));
            }
            let next = match how {
                "toggle" => !wall.palette_open(),
                "open" | "on" => true,
                "close" | "off" => false,
                other => {
                    return Err(format!(
                        "palette takes toggle|open|close|size, not '{other}'"
                    ));
                }
            };
            wall.set_palette_open(next);
            Ok(CommandReply::ok(
                if next {
                    "palette open"
                } else {
                    "palette closed"
                },
                Some(json!({ "open": next })),
            ))
        },
    );

    reg(
        router,
        "wall.agent.earlier",
        "<id>",
        "Load an earlier window of transcript events into a terminal's Agent View",
        |args, wall| {
            let first_slice = &args[..args.len().min(1)];
            let ids = terminal_ids(wall, first_slice, 1)?;
            let id = &ids[0];
            let r = wall.agent_load_earlier(id)?;
            Ok(CommandReply::ok(
                format!("loaded {} earlier event(s) on {id}", r.loaded),
                Some(json!(r)),
            ))
        },
    );

    reg(
        router,
        "wall.agent.follow",
        "<id> [tail|on|off|toggle]",
        "Pin or unpin a terminal's Agent View to its live tail (clearing unread when pinned)",
        |args, wall| {
            let first_slice = &args[..args.len().min(1)];
            let ids = terminal_ids(wall, first_slice, 1)?;
            let id = &ids[0];
            let mode = args.get(1).map_or("tail", String::as_str);
            if !matches!(mode, "tail" | "on" | "off" | "toggle") {
                return Err(format!(
                    "agent follow takes tail|on|off|toggle, not '{mode}'"
                ));
            }
            let stick_bottom = wall.agent_set_stick_bottom(id, mode)?;
            let state = if stick_bottom {
                "following tail"
            } else {
                "unpinned"
            };
            Ok(CommandReply::ok(
                format!("{id} agent view {state}"),
                Some(json!({ "id": id, "stickBottom": stick_bottom })),
            ))
        },
    );

    reg(
        router,
        "wall.token",
        "<token | url#token=…>",
        "Set the relay capability token and reconnect without reloading the page",
        |args, wall| {
            let Some((bridge_host, bridge_port)) = wall.relay_endpoint() else {
                return Err("the wall is not running".into());
            };
            let raw = args.first().map_or("", |s| s.trim());
            if raw.is_empty() {
                return Err("wall.token takes a token or a URL carrying #token=…".into());
            }
            let tok = if raw.contains("://") {
                let Ok(ep) = parse_relay_endpoint(raw, Some(&bridge_host), false) else {
                    return Err("wall.token takes a token or a valid URL carrying #token=…".into());
                };
                let Some(tok) = ep.token else {
                    return Err("wall.token takes a token or a valid URL carrying #token=…".into());
                };
                let norm_bridge_host = normalize_relay_host(Some(&bridge_host));
                if ep.host != norm_bridge_host || ep.port != bridge_port {
                    return Err(format!(
                        "URL targets {}:{}, but relay is {}:{bridge_port}",
                        ep.host, ep.port, norm_bridge_host
                    ));
                }
                tok
            } else {
                let Some(tok) = parse_relay_token_input(raw) else {
                    return Err("wall.token takes a token or a URL carrying #token=…".into());
                };
                tok
            };
            wall.set_relay_token(&tok)?;
            Ok(CommandReply::ok(
                "relay token updated; reconnecting",
                Some(json!({ "hasToken": true })),
            ))
        },
    );
}

/// The layout history's verbs (2026-12-02, `crate::history`).
fn register_history_commands<W: WallApi + 'static>(router: &mut CommandRouter<W>) {
    reg(
        router,
        "wall.undo",
        "",
        "Undo the last layout change (a move, resize, name, hide or group change; an agent's burst is one)",
        |_args, wall| {
            let said = wall.history_undo()?;
            let (u, r) = wall.history_depth();
            Ok(CommandReply::ok(
                format!("undone: {said} · undo {u} · redo {r}"),
                Some(json!({ "undone": said, "undo": u, "redo": r })),
            ))
        },
    );
    reg(
        router,
        "wall.redo",
        "",
        "Redo the last undone layout change",
        |_args, wall| {
            let said = wall.history_redo()?;
            let (u, r) = wall.history_depth();
            Ok(CommandReply::ok(
                format!("redone: {said} · undo {u} · redo {r}"),
                Some(json!({ "redone": said, "undo": u, "redo": r })),
            ))
        },
    );
    reg(
        router,
        "wall.history",
        "[n] [by]",
        "The newest layout changes, newest first (default 20): who made each (person, agent:NAME, sys:WHAT) and what was run; `by` keeps those whose maker starts with it",
        |args, wall| {
            let n = match args.first() {
                Some(raw) => raw
                    .parse::<usize>()
                    .map_err(|_| format!("n is a count, not '{raw}'"))?,
                None => 20,
            };
            let by = args.get(1).map(String::as_str);
            let entries = wall.history_log(n, by)?;
            let (u, r) = wall.history_depth();
            let mut text = format!("{} entries · undo {u} · redo {r}", entries.len());
            for e in &entries {
                text.push_str(&format!("\n{} {} {} {}", e.id, e.at, e.by, e.what));
            }
            Ok(CommandReply::ok(
                text,
                Some(json!({ "entries": entries, "undo": u, "redo": r })),
            ))
        },
    );
    reg(
        router,
        "wall.history.begin",
        "<actor> | agent <name>",
        "Open a history burst for `agent NAME` (or a person `actor`): from here to wall.history.end undoes as one step, changes others make meanwhile included; verbs from wallctl until then are its maker's. Ends any open burst",
        |args, wall| {
            let actor = match args {
                [kind, name, ..] if kind == "agent" => crate::history::Actor::Agent(name.clone()),
                [who, ..] => crate::history::Actor::Person(who.clone()),
                [] => crate::history::Actor::Person(String::new()),
            };
            let label = actor.label();
            wall.history_begin(actor)?;
            Ok(CommandReply::ok(format!("history group open for {label}"), None))
        },
    );
    reg(
        router,
        "wall.history.end",
        "[<actor> | agent <name>]",
        "End the open history burst, folding it into one step (refused when it names someone else's)",
        |args, wall| {
            let actor = match args {
                [kind, name, ..] if kind == "agent" => Some(crate::history::Actor::Agent(name.clone())),
                [who, ..] => Some(crate::history::Actor::Person(who.clone())),
                [] => None,
            };
            wall.history_end(actor)?;
            Ok(CommandReply::ok("history group closed", None))
        },
    );
}

/// `wall.clip.*` and `wall.clips` (edges v2, 2026-12-04): clips a person places
/// on the graph's wires ([`crate::clips`]).
fn register_clip_verbs<W: WallApi + 'static>(router: &mut CommandRouter<W>) {
    use crate::clips::ClipOp;
    fn num(args: &[String], i: usize, what: &str) -> Result<f64, String> {
        let raw = args.get(i).ok_or_else(|| format!("missing {what}"))?;
        raw.parse::<f64>()
            .ok()
            .filter(|v| v.is_finite())
            .ok_or_else(|| format!("{what} must be a number, not '{raw}'"))
    }
    fn id(args: &[String], usage: &str) -> Result<String, String> {
        args.first()
            .cloned()
            .ok_or_else(|| format!("usage: {usage}"))
    }
    fn done(said: String) -> Result<CommandReply, String> {
        Ok(CommandReply::ok(said, None))
    }

    reg(
        router,
        "wall.clips",
        "",
        "The clips on the graph's wires: where each is, which way its wires run, whether it is pinned, and the wires it holds, in slot order",
        |_args, wall| {
            let clips = wall.clips();
            let mut out = vec![format!("{} clip{}", clips.len(), if clips.len() == 1 { "" } else { "s" })];
            for (id, c) in &clips {
                let wires: Vec<String> = c.strands.iter().map(|p| p.label()).collect();
                out.push(format!(
                    "clip {id} at {:.1} {:.1} angle {}{}: {}",
                    c.x,
                    c.y,
                    c.angle,
                    if c.pinned { " pinned" } else { "" },
                    if wires.is_empty() { "(empty)".to_string() } else { wires.join(", ") },
                ));
            }
            let data = json!(clips.iter().map(|(id, c)| json!({
                "id": id, "x": c.x, "y": c.y, "angle": c.angle, "pinned": c.pinned,
                "wires": c.strands.iter().map(|p| [p.a.clone(), p.b.clone()]).collect::<Vec<_>>(),
            })).collect::<Vec<_>>());
            Ok(CommandReply::ok(out.join("\n"), Some(data)))
        },
    );

    reg(
        router,
        "wall.clip.add",
        "<x> <y> [angle] [<a> <b>]…",
        "Place a clip at world x y, its wires running at angle degrees (default 0, along x), holding the wires between each pair of agents or terminals named",
        |args, wall| {
            let usage = "wall.clip.add <x> <y> [angle] [<a> <b>]…";
            let at = Point::new(num(args, 0, "x")?, num(args, 1, "y")?);
            let rest = &args[2.min(args.len())..];
            let (angle, rest) = match rest.first().and_then(|a| a.parse::<f64>().ok()) {
                Some(a) if !a.is_finite() => {
                    return Err(format!("the angle must be a finite number, not '{}'", rest[0]))
                }
                Some(a) if rest.len() % 2 == 1 => (a, &rest[1..]),
                _ => (0.0, rest),
            };
            if rest.len() % 2 == 1 {
                return Err(format!("usage: {usage} (wires come in pairs)"));
            }
            let wires = rest
                .chunks(2)
                .map(|c| wall.graph_pair(&c[0], &c[1]))
                .collect::<Result<Vec<_>, _>>()?;
            done(wall.clip_op(ClipOp::Add { at, angle, wires })?)
        },
    );

    reg(
        router,
        "wall.clip.tie",
        "<clip> <a> <b>",
        "Put the wire between two agents or terminals into a clip: it runs through it with the clip's other wires, side by side",
        |args, wall| {
            let usage = "wall.clip.tie <clip> <a> <b>";
            let (Some(a), Some(b)) = (args.get(1), args.get(2)) else {
                return Err(format!("usage: {usage}"));
            };
            let wire = wall.graph_pair(a, b)?;
            done(wall.clip_op(ClipOp::Tie { id: id(args, usage)?, wire })?)
        },
    );

    reg(
        router,
        "wall.clip.untie",
        "<clip> <a> <b>",
        "Take a wire out of a clip; a clip left holding nothing goes, unless it is pinned",
        |args, wall| {
            let usage = "wall.clip.untie <clip> <a> <b>";
            let (Some(a), Some(b)) = (args.get(1), args.get(2)) else {
                return Err(format!("usage: {usage}"));
            };
            let wire = wall.graph_pair(a, b)?;
            done(wall.clip_op(ClipOp::Untie {
                id: id(args, usage)?,
                wire,
            })?)
        },
    );

    reg(
        router,
        "wall.clip.move",
        "<clip> <x> <y>",
        "Move a clip to world x y; its wires follow",
        |args, wall| {
            let usage = "wall.clip.move <clip> <x> <y>";
            let at = Point::new(num(args, 1, "x")?, num(args, 2, "y")?);
            done(wall.clip_op(ClipOp::Move {
                id: id(args, usage)?,
                at,
            })?)
        },
    );

    reg(
        router,
        "wall.clip.rotate",
        "<clip> <degrees>|+<degrees>|-<degrees>",
        "Turn a clip: to an angle, or by one with a sign (+15, -15); its wires run through it that way",
        |args, wall| {
            let usage = "wall.clip.rotate <clip> <degrees>|+<degrees>|-<degrees>";
            let raw = args.get(1).ok_or_else(|| format!("usage: {usage}"))?;
            let by = raw.starts_with('+') || raw.starts_with('-');
            let angle = num(args, 1, "the angle")?;
            done(wall.clip_op(ClipOp::Rotate { id: id(args, usage)?, angle, by })?)
        },
    );

    reg(
        router,
        "wall.clip.pin",
        "<clip> [on|off]",
        "Pin a clip so it stays, ghosted, when its last wire goes (off: an empty clip goes)",
        |args, wall| {
            let usage = "wall.clip.pin <clip> [on|off]";
            let on = match args.get(1).map(String::as_str) {
                None | Some("on") => true,
                Some("off") => false,
                Some(w) => return Err(format!("wall.clip.pin takes on or off, not '{w}'")),
            };
            done(wall.clip_op(ClipOp::Pin {
                id: id(args, usage)?,
                on,
            })?)
        },
    );

    reg(
        router,
        "wall.clip.remove",
        "<clip>",
        "Remove a clip; its wires go back to being bundled",
        |args, wall| {
            let usage = "wall.clip.remove <clip>";
            done(wall.clip_op(ClipOp::Remove {
                id: id(args, usage)?,
            })?)
        },
    );

    reg(
        router,
        "wall.clip.gather",
        "<clip>",
        "Tie into a clip the wires its bar lies across (what dropping a dragged clip on wires does)",
        |args, wall| {
            let usage = "wall.clip.gather <clip>";
            done(wall.clip_op(ClipOp::Gather { id: id(args, usage)? })?)
        },
    );

    reg(
        router,
        "wall.clip.draw",
        "",
        "Tie wires: the next drag on the empty canvas draws a tie line, as an Option-Shift drag does (across wires it places a clip, across a clip it removes it)",
        |_args, wall| {
            wall.arm_tie_line();
            Ok(CommandReply::ok(
                "drag across wires on the empty canvas to tie them",
                None,
            ))
        },
    );

    reg(
        router,
        "wall.clip.cut",
        "<x1> <y1> <x2> <y2>",
        "A tie line from one world point to another (what an Option-Shift drag on the empty canvas draws): across a clip it removes it; ending on a clip it ties the wires it crossed into that one; otherwise it places a clip where it crossed them",
        |args, wall| {
            let from = Point::new(num(args, 0, "x1")?, num(args, 1, "y1")?);
            let to = Point::new(num(args, 2, "x2")?, num(args, 3, "y2")?);
            done(wall.clip_op(ClipOp::Cut { from, to })?)
        },
    );
}

/// `wall.practice.edit` usage.
pub const PRACTICE_EDIT_USAGE: &str =
    "usage: wall.practice.edit <path> --base <blob> --why <text> [--proposal <id>] -- <content...>";
/// `wall.practice.propose` usage.
pub const PRACTICE_PROPOSE_USAGE: &str =
    "usage: wall.practice.propose <path> --why <text> [--base <blob>] -- <what...>";
/// `wall.practice.answer` usage.
pub const PRACTICE_ANSWER_USAGE: &str =
    "usage: wall.practice.answer <id> <accept|decline|comment|withdraw> [--] <note...>";
/// What `wall.practice.answer` can do to a proposal.
pub const PRACTICE_ANSWER_ACTIONS: [&str; 4] = ["accept", "decline", "comment", "withdraw"];

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;

    use super::*;
    use crate::input::Platform;
    use crate::keymap::{help_sections, search_help, HelpVerb};

    #[derive(Clone, Debug, Default)]
    struct FakeTerm {
        name: String,
        hidden: bool,
        selected_text: String,
        pasted: Vec<String>,
        paste_ok: bool,
        alt_screen: bool,
    }

    #[derive(Clone, Debug)]
    struct OpenMenuRecord {
        target: MenuTarget,
        at: Point,
    }

    struct FakeWall {
        order: Vec<String>,
        terms: BTreeMap<String, FakeTerm>,
        groups: BTreeMap<String, GroupSummary>,
        selection: Vec<String>,
        focused_id: Option<String>,
        focus_history: Vec<String>,
        focus_index: isize,
        fits: usize,
        spawn_counter: usize,
        clipboard: String,
        clipboard_err: Option<String>,
        selection_clipboard: String,
        notices: Vec<String>,
        fullscreen: FullscreenStatus,
        panels: BTreeMap<String, PanelPlacement>,
        palette_open: bool,
        palette_size: PanelSize,
        agent_stick_bottom: BTreeMap<String, bool>,
        termd_state: String,
        termd_lost: bool,
        view: (f64, f64),
        menu: Option<OpenMenuRecord>,
        config: BTreeMap<String, Value>,
        bus: BusView,
        attached_map: BTreeMap<String, String>,
        agent_open: BTreeMap<String, (bool, String, Option<String>)>,
        relay: Option<(String, u16)>,
        relay_token: Option<String>,
    }

    impl Default for FakeWall {
        fn default() -> Self {
            let mut config = BTreeMap::new();
            for &key in crate::config::WALL_CONFIG_KEYS {
                config.insert(key.to_string(), default_fallback_knob(key).unwrap());
            }
            Self {
                order: Vec::new(),
                terms: BTreeMap::new(),
                groups: BTreeMap::new(),
                selection: Vec::new(),
                focused_id: None,
                focus_history: Vec::new(),
                focus_index: -1,
                fits: 0,
                spawn_counter: 0,
                clipboard: String::new(),
                clipboard_err: None,
                selection_clipboard: String::new(),
                notices: Vec::new(),
                fullscreen: FullscreenStatus::default(),
                panels: BTreeMap::new(),
                palette_open: false,
                palette_size: PanelSize::default(),
                agent_stick_bottom: BTreeMap::new(),
                termd_state: "ok".to_string(),
                termd_lost: false,
                view: (800.0, 600.0),
                menu: None,
                config,
                bus: BusView {
                    snapshot_host: None,
                    reason: "not connected to the agent bus".to_string(),
                    hosts: Vec::new(),
                    stale: None,
                },
                attached_map: BTreeMap::new(),
                agent_open: BTreeMap::new(),
                relay: Some(("localhost".to_string(), 8080)),
                relay_token: None,
            }
        }
    }

    impl FakeWall {
        fn add_term(&mut self, id: &str, hidden: bool) {
            self.order.push(id.to_string());
            self.terms.insert(
                id.to_string(),
                FakeTerm {
                    name: id.to_string(),
                    hidden,
                    selected_text: String::new(),
                    pasted: Vec::new(),
                    paste_ok: true,
                    alt_screen: false,
                },
            );
        }

        fn panel_key(kind: PanelKind) -> &'static str {
            match kind {
                PanelKind::Sidebar => "sidebar",
                PanelKind::Fleet => "fleet",
                PanelKind::Status => "status",
                PanelKind::Settings => "settings",
                PanelKind::Help => "help",
            }
        }
    }

    impl WallApi for FakeWall {
        fn snapshot(&self) -> WallSnapshot {
            let terminals = self
                .order
                .iter()
                .filter_map(|id| {
                    let t = self.terms.get(id)?;
                    Some(TerminalSummary {
                        id: id.clone(),
                        name: t.name.clone(),
                        hidden: t.hidden,
                        group: self.group_of(id),
                        generation: None,
                        conn_state: None,
                    })
                })
                .collect();
            let groups = self.groups.values().cloned().collect();
            WallSnapshot {
                terminals,
                groups,
                selection: self.selection.clone(),
            }
        }

        fn has_terminal(&self, id: &str) -> bool {
            self.terms.contains_key(id)
        }

        fn is_shown(&self, id: &str) -> bool {
            self.terms.get(id).is_some_and(|t| !t.hidden)
        }

        fn shown_order(&self) -> Vec<String> {
            self.order
                .iter()
                .filter(|id| self.is_shown(id))
                .cloned()
                .collect()
        }

        fn focused_id(&self) -> Option<String> {
            self.focused_id.clone()
        }

        fn hide(&mut self, id: &str) -> Result<(), String> {
            if let Some(t) = self.terms.get_mut(id) {
                t.hidden = true;
            }
            self.selection.retain(|x| x != id);
            Ok(())
        }

        fn show(&mut self, id: &str) -> Result<(), String> {
            if let Some(t) = self.terms.get_mut(id) {
                t.hidden = false;
            }
            Ok(())
        }

        fn focus(&mut self, id: &str) -> Result<(), String> {
            self.focused_id = Some(id.to_string());
            Ok(())
        }

        fn focus_and_frame(&mut self, id: &str) -> Result<(), String> {
            self.focused_id = Some(id.to_string());
            self.fits += 1;
            Ok(())
        }

        fn spawn(&mut self, _at: Option<Point>) -> Result<String, String> {
            self.spawn_counter += 1;
            let id = format!("spawn-{}", self.spawn_counter);
            self.add_term(&id, false);
            self.focused_id = Some(id.clone());
            Ok(id)
        }

        fn fit_all(&mut self) -> Result<(), String> {
            self.fits += 1;
            Ok(())
        }

        fn close_terminal(&mut self, id: &str) -> Result<CommandReply, String> {
            self.terms.remove(id);
            self.order.retain(|x| x != id);
            Ok(CommandReply::ok(
                format!("closed {id}"),
                Some(json!({ "id": id })),
            ))
        }

        fn rename_terminal(&mut self, id: &str, name: &str) -> Result<(), String> {
            if let Some(t) = self.terms.get_mut(id) {
                t.name = if name.is_empty() {
                    id.to_string()
                } else {
                    name.to_string()
                };
            }
            Ok(())
        }

        fn terminal_name(&self, id: &str) -> String {
            self.terms
                .get(id)
                .map_or_else(|| id.to_string(), |t| t.name.clone())
        }

        fn selection(&self) -> Vec<String> {
            self.selection.clone()
        }

        fn select(&mut self, ids: &[String]) -> Result<(), String> {
            self.selection = ids.iter().filter(|id| self.is_shown(id)).cloned().collect();
            Ok(())
        }

        fn terminal_selection_text(&self, id: &str) -> String {
            self.terms
                .get(id)
                .map_or_else(String::new, |t| t.selected_text.clone())
        }

        fn selection_clipboard(&self) -> String {
            self.selection_clipboard.clone()
        }

        fn write_clipboard(&mut self, text: &str) -> Result<(), String> {
            if let Some(err) = &self.clipboard_err {
                return Err(err.clone());
            }
            self.clipboard = text.to_string();
            Ok(())
        }

        fn read_clipboard(&mut self) -> Result<String, String> {
            if let Some(err) = &self.clipboard_err {
                return Err(err.clone());
            }
            Ok(self.clipboard.clone())
        }

        fn paste_into_terminal(&mut self, id: &str, text: &str) -> Result<bool, String> {
            let Some(t) = self.terms.get_mut(id) else {
                return Ok(false);
            };
            if !t.paste_ok {
                return Ok(false);
            }
            t.pasted.push(text.to_string());
            Ok(true)
        }

        fn notify(&mut self, message: &str) {
            self.notices.push(message.to_string());
        }

        fn fullscreen_info(&self) -> FullscreenStatus {
            self.fullscreen.clone()
        }

        fn fullscreen_exit(&mut self) -> Result<(), String> {
            self.fullscreen = FullscreenStatus::default();
            Ok(())
        }

        fn fullscreen_enter_default(&mut self, id: &str) -> Result<bool, String> {
            let rg = (self.fullscreen.mode == "group")
                .then(|| self.fullscreen.group_id.clone())
                .flatten()
                .filter(|g| self.group_of(id).as_deref() == Some(g.as_str()));
            self.fullscreen_enter(id, rg.as_deref())
        }

        fn fullscreen_enter(
            &mut self,
            id: &str,
            return_group: Option<&str>,
        ) -> Result<bool, String> {
            if !self.is_shown(id) {
                return Ok(false);
            }
            self.fullscreen = FullscreenStatus {
                active: true,
                mode: "single".to_string(),
                target: Some(id.to_string()),
                id: Some(id.to_string()),
                group_id: None,
                return_group: return_group.map(str::to_string),
                maximized: false,
                line_px: 18.0,
                state: Some(json!({ "id": id, "linePx": 18.0 })),
            };
            Ok(true)
        }

        fn fullscreen_enter_group(&mut self, gid: &str) -> Result<bool, String> {
            let Some(g) = self.groups.get(gid) else {
                return Ok(false);
            };
            if !g.members.iter().any(|m| self.is_shown(m)) {
                return Ok(false);
            }
            self.fullscreen = FullscreenStatus {
                active: true,
                mode: "group".to_string(),
                target: Some(gid.to_string()),
                id: None,
                group_id: Some(gid.to_string()),
                return_group: None,
                maximized: true,
                line_px: 18.0,
                state: Some(json!({ "groupId": gid, "linePx": 18.0 })),
            };
            Ok(true)
        }

        fn maximize_enter(&mut self, id: &str) -> Result<bool, String> {
            if !self.is_shown(id) {
                return Ok(false);
            }
            match self.group_of(id) {
                Some(gid) => self.fullscreen_enter_group(&gid),
                None => {
                    let entered = self.fullscreen_enter(id, None)?;
                    self.fullscreen.maximized = entered;
                    Ok(entered)
                }
            }
        }

        fn fullscreen_text(&mut self, dir: i32) -> Result<Option<f64>, String> {
            if !self.fullscreen.active {
                return Ok(None);
            }
            self.fullscreen.line_px = match dir {
                1 => self.fullscreen.line_px * 1.1,
                -1 => self.fullscreen.line_px / 1.1,
                _ => 18.0,
            };
            Ok(Some(self.fullscreen.line_px))
        }

        fn has_group(&self, gid: &str) -> bool {
            self.groups.contains_key(gid)
        }

        fn group_of(&self, id: &str) -> Option<String> {
            self.groups
                .iter()
                .find(|(_, g)| g.members.iter().any(|m| m == id))
                .map(|(gid, _)| gid.clone())
        }

        fn group_info(&self, gid: &str) -> Result<GroupSummary, String> {
            self.groups
                .get(gid)
                .cloned()
                .ok_or_else(|| format!("no group '{gid}'"))
        }

        fn group_name(&self, gid: &str) -> Result<String, String> {
            Ok(self.group_info(gid)?.name)
        }

        fn group_create(&mut self, ids: &[String]) -> Result<String, String> {
            let n = self.groups.len() + 1;
            let gid = format!("g-{n}");
            self.groups.insert(
                gid.clone(),
                GroupSummary {
                    id: gid.clone(),
                    name: format!("group {n}"),
                    layout: "tile".to_string(),
                    columns: 2,
                    gap: 2.0,
                    bars: None,
                    members: ids.to_vec(),
                    parent: None,
                    team: None,
                },
            );
            Ok(gid)
        }

        fn group_add(&mut self, gid: &str, ids: &[String]) -> Result<(), String> {
            let g = self
                .groups
                .get_mut(gid)
                .ok_or_else(|| format!("no group '{gid}'"))?;
            for id in ids {
                if !g.members.contains(id) {
                    g.members.push(id.clone());
                }
            }
            Ok(())
        }

        fn group_remove(&mut self, ids: &[String]) -> Result<(), String> {
            for g in self.groups.values_mut() {
                g.members.retain(|m| !ids.contains(m));
            }
            Ok(())
        }

        fn group_ungroup(&mut self, gid: &str) -> Result<(), String> {
            self.groups
                .remove(gid)
                .ok_or_else(|| format!("no group '{gid}'"))?;
            Ok(())
        }

        fn group_set_layout(
            &mut self,
            gid: &str,
            layout: &str,
            gap: Option<f64>,
        ) -> Result<(), String> {
            let g = self
                .groups
                .get_mut(gid)
                .ok_or_else(|| format!("no group '{gid}'"))?;
            g.layout = layout.to_string();
            if let Some(gv) = gap {
                g.gap = gv;
            }
            Ok(())
        }

        fn group_set_bars(&mut self, gid: &str, on: bool) -> Result<(), String> {
            let g = self
                .groups
                .get_mut(gid)
                .ok_or_else(|| format!("no group '{gid}'"))?;
            g.bars = Some(on);
            Ok(())
        }

        fn group_set_gap(&mut self, gid: &str, gap: f64) -> Result<(), String> {
            let g = self
                .groups
                .get_mut(gid)
                .ok_or_else(|| format!("no group '{gid}'"))?;
            g.gap = gap;
            Ok(())
        }

        fn group_rename(&mut self, gid: &str, name: &str) -> Result<(), String> {
            let g = self
                .groups
                .get_mut(gid)
                .ok_or_else(|| format!("no group '{gid}'"))?;
            g.name = if name.is_empty() {
                format!("group {}", gid.trim_start_matches("g-"))
            } else {
                name.to_string()
            };
            Ok(())
        }

        fn group_move(&mut self, gid: &str, _dx: f64, _dy: f64) -> Result<(), String> {
            self.group_info(gid)?;
            Ok(())
        }

        fn frame_group(&mut self, gid: &str) -> Result<bool, String> {
            let g = self.group_info(gid)?;
            let any_shown = g.members.iter().any(|m| self.is_shown(m));
            if any_shown {
                self.fits += 1;
            }
            Ok(any_shown)
        }

        fn split_terminal(&mut self, _dir: &str, id: Option<&str>) -> Result<String, String> {
            let Some(base) = id else {
                return Err("no terminal to split".into());
            };
            let born = self.spawn(None)?;
            if let Some(gid) = self.group_of(base) {
                self.group_add(&gid, std::slice::from_ref(&born))?;
            } else {
                self.group_create(&[base.to_string(), born.clone()])?;
            }
            Ok(born)
        }

        fn focus_pane(&mut self, dir: &str) -> Result<Option<String>, String> {
            if dir == "right" {
                if let Some(second) = self.shown_order().get(1).cloned() {
                    self.focused_id = Some(second.clone());
                    return Ok(Some(second));
                }
            }
            Ok(None)
        }

        fn group_move_pane(&mut self, id: &str, dir: &str) -> Result<Option<String>, String> {
            let Some(gid) = self.group_of(id) else {
                return Err(format!("'{id}' is in no group"));
            };
            let g = self.groups.get_mut(&gid).unwrap();
            if dir == "down" && g.members.len() >= 2 && g.members[0] == id {
                g.members.swap(0, 1);
                return Ok(Some(g.members[0].clone()));
            }
            Ok(None)
        }

        fn step_focus_history(&mut self, dir: i32) -> Result<Option<String>, String> {
            let next_idx = self.focus_index + dir as isize;
            if next_idx < 0 || next_idx as usize >= self.focus_history.len() {
                return Ok(None);
            }
            self.focus_index = next_idx;
            let id = self.focus_history[next_idx as usize].clone();
            self.focused_id = Some(id.clone());
            Ok(Some(id))
        }

        fn panel(&self, kind: PanelKind) -> PanelPlacement {
            self.panels
                .get(Self::panel_key(kind))
                .cloned()
                .unwrap_or_default()
        }

        fn set_panel(&mut self, kind: PanelKind, patch: PanelPatch) {
            let mut cur = self.panel(kind);
            if let Some(open) = patch.open {
                cur.open = open;
            }
            if let Some(side) = patch.side {
                cur.side = side;
            }
            if let Some(fl) = patch.float {
                cur.float = Some(fl.into());
            }
            if let Some(col) = patch.collapsed {
                cur.collapsed = col;
            }
            if let Some(mode) = patch.mode {
                cur.mode = Some(mode);
            }
            if let Some(size) = patch.size {
                cur.size = size;
            }
            if let Some(section) = patch.section {
                cur.section = Some(section);
            }
            self.panels.insert(Self::panel_key(kind).to_string(), cur);
        }

        fn termd_state(&self) -> String {
            self.termd_state.clone()
        }

        fn termd_dismiss_lost(&mut self) -> bool {
            let was = self.termd_lost;
            self.termd_lost = false;
            was
        }

        fn view_size(&self) -> (f64, f64) {
            self.view
        }

        fn terminal_screen_box(&self, _id: &str) -> Result<ScreenBox, String> {
            Ok(ScreenBox {
                left: 100.0,
                top: 50.0,
                right: 200.0,
                bottom: 70.0,
            })
        }

        fn group_header_screen_box(&self, gid: &str) -> Result<Option<ScreenBox>, String> {
            if self.groups.contains_key(gid) {
                Ok(Some(ScreenBox {
                    left: 100.0,
                    top: 50.0,
                    right: 200.0,
                    bottom: 70.0,
                }))
            } else {
                Ok(None)
            }
        }

        fn open_menu(&mut self, target: MenuTarget, at: Point) -> Result<Value, String> {
            self.menu = Some(OpenMenuRecord {
                target: target.clone(),
                at,
            });
            Ok(json!({ "target": target, "at": { "x": at.x, "y": at.y } }))
        }

        fn close_menu(&mut self) {
            self.menu = None;
        }

        fn config_entries(&self) -> Vec<(String, Value)> {
            self.config
                .iter()
                .map(|(k, v)| (k.clone(), v.clone()))
                .collect()
        }

        fn config_get(&self, key: &str) -> Result<Value, String> {
            self.config.get(key).cloned().ok_or_else(|| {
                let names = crate::config::WALL_CONFIG_KEYS.join(", ");
                format!("unknown wall knob '{key}' (knobs: {names})")
            })
        }

        fn config_set(&mut self, key: &str, value: Value) -> Result<Value, String> {
            self.config.insert(key.to_string(), value.clone());
            Ok(value)
        }

        fn config_reset(&mut self, key: &str) -> Result<Value, String> {
            let v = default_fallback_knob(key)?;
            self.config.insert(key.to_string(), v.clone());
            Ok(v)
        }

        fn bus_view(&self) -> BusView {
            self.bus.clone()
        }

        fn terminals_attached_to(&self, target: &str) -> Vec<String> {
            self.attached_map
                .iter()
                .filter(|(_, t)| t.as_str() == target)
                .map(|(id, _)| id.clone())
                .collect()
        }

        fn attach_agent(&mut self, target: &str) -> Result<AttachOutcome, String> {
            if target.starts_with("dead-") {
                return Err(format!("'{target}' has no live session to attach to"));
            }
            if let Some((existing_id, _)) =
                self.attached_map.iter().find(|(_, t)| t.as_str() == target)
            {
                return Ok(AttachOutcome {
                    id: existing_id.clone(),
                    existing: true,
                });
            }
            let id = if target.contains('@') {
                "term-remote-1".to_string()
            } else {
                agent_screen_id(target)
            };
            self.add_term(&id, false);
            self.attached_map.insert(id.clone(), target.to_string());
            Ok(AttachOutcome {
                id,
                existing: false,
            })
        }

        fn agent_set_open(&mut self, id: &str, how: &str) -> Result<AgentOpenResult, String> {
            if !self.has_terminal(id) {
                return Err(format!("no terminal '{id}'"));
            }
            let entry = self.agent_open.entry(id.to_string()).or_insert((
                false,
                "right".to_string(),
                Some("sess-1".to_string()),
            ));
            match how {
                "close" | "off" => entry.0 = false,
                "open" | "on" => entry.0 = true,
                "toggle" => entry.0 = !entry.0,
                side if AGENT_SIDES.contains(&side) => {
                    entry.0 = true;
                    entry.1 = side.to_string();
                }
                other => return Err(format!("unknown agent view mode '{other}'")),
            }
            Ok(AgentOpenResult {
                open: entry.0,
                side: entry.1.clone(),
                session: entry.2.clone(),
                missing: None,
            })
        }

        fn agent_set_side(&mut self, id: &str, side: &str) -> Result<AgentSideResult, String> {
            let entry = self.agent_open.entry(id.to_string()).or_insert((
                true,
                side.to_string(),
                Some("sess-1".to_string()),
            ));
            entry.1 = side.to_string();
            Ok(AgentSideResult {
                side: side.to_string(),
            })
        }

        fn agent_set_filter(
            &mut self,
            _id: &str,
            mode: &str,
            categories: &[String],
        ) -> Result<Value, String> {
            Ok(json!({ "mode": mode, "categories": categories }))
        }

        fn agent_set_bulk_expanded(
            &mut self,
            _id: &str,
            expanded: bool,
            _categories: &[String],
        ) -> Result<AgentBulkExpandResult, String> {
            Ok(AgentBulkExpandResult {
                changed: usize::from(expanded),
            })
        }

        fn agent_toggle_event(
            &mut self,
            _id: &str,
            event_id: &str,
            how: &str,
        ) -> Result<AgentToggleEventResult, String> {
            Ok(AgentToggleEventResult {
                event_id: event_id.to_string(),
                expanded: how != "off",
            })
        }

        fn agent_show_full_body(&mut self, _id: &str, _event_id: &str) -> Result<(), String> {
            Ok(())
        }

        fn agent_jump(&mut self, id: &str, target: &str) -> Result<AgentJumpResult, String> {
            if self.terms.get(id).is_some_and(|t| t.alt_screen) {
                let msg = format!("{id} is on the alternate screen");
                self.notify(&msg);
                return Err(msg);
            }
            if target == "live" {
                Ok(AgentJumpResult {
                    live: true,
                    event_id: "live".to_string(),
                    offset: 0,
                })
            } else {
                Ok(AgentJumpResult {
                    live: false,
                    event_id: target.to_string(),
                    offset: 56,
                })
            }
        }

        fn agent_load_earlier(&mut self, _id: &str) -> Result<AgentEarlierResult, String> {
            Ok(AgentEarlierResult { loaded: 1 })
        }

        fn palette_open(&self) -> bool {
            self.palette_open
        }

        fn set_palette_open(&mut self, open: bool) {
            self.palette_open = open;
        }

        fn palette_size(&self) -> PanelSize {
            self.palette_size
        }

        fn set_palette_size(&mut self, size: PanelSize) {
            self.palette_size = size;
        }

        fn agent_set_stick_bottom(&mut self, id: &str, mode: &str) -> Result<bool, String> {
            let cur = self.agent_stick_bottom.get(id).copied().unwrap_or(true);
            let next = match mode {
                "off" => false,
                "toggle" => !cur,
                _ => true,
            };
            self.agent_stick_bottom.insert(id.to_string(), next);
            Ok(next)
        }

        fn relay_endpoint(&self) -> Option<(String, u16)> {
            self.relay.clone()
        }

        fn set_relay_token(&mut self, token: &str) -> Result<(), String> {
            self.relay_token = Some(token.to_string());
            Ok(())
        }
    }

    fn wall_router() -> CommandRouter<FakeWall> {
        let mut r = CommandRouter::new(FakeWall::default());
        register_wall_commands(&mut r);
        r
    }

    #[test]
    fn registers_all_54_wall_verbs_plus_call_and_help_and_feeds_help_sections() {
        let r = wall_router();
        let cmds = r.list_commands();
        // 54 JS wall.* verbs + wall.focus + wall.palette + wall.agent.follow + wall.mode
        // + the five wall.graph verbs + wall.focus.publish + the five history
        // verbs (wall.undo, wall.redo, wall.history, .begin, .end) +
        // wall.group.nest (which refuses: columns are one level deep) +
        // wall.maximize and wall.column.tabs (2026-12-11; wall.fullscreen.pane,
        // wall.group.unnest and wall.group.columns retired) + wall.clips and the ten wall.clip
        // verbs + wall.fleet + wall.fleet.{open,close,tasks,decisions,backup,
        // prune,untrack,track} + wall.agent.{approve,deny,resume,revive,cleanup}
        // + wall.task.{claim,update,done} + wall.decision.answer +
        // wall.friction.resolve + wall.practice.{edit,propose,answer} +
        // wall.agent.{new,form} + wall.kit
        // + wall.view{,.agent,.task,.decision,.session,.friction,.data,.practice,.list,
        // .answer,.note,.back,.sort,.fold,.filter,.confirm,.rail,.practice.edit,
        // .practice.propose} + wall.arrange + wall.go + wall.attention + wall.column.width
        // + wall.overview + wall.pan + wall.strip.{focus,move,consume,float,sort}
        // + wall.desk.{enter,leave,send,size,scale} + call + help.
        assert_eq!(cmds.len(), 144);

        let help_verbs: Vec<HelpVerb<'_>> = cmds
            .iter()
            .map(|c| HelpVerb {
                name: &c.name,
                usage: &c.usage,
                description: &c.description,
            })
            .collect();
        let sections = help_sections(Platform::Mac, "ctrl alt meta", &help_verbs).unwrap();
        let found = search_help(&sections, "hide terminal");
        assert!(found
            .iter()
            .flat_map(|s| s.rows.iter().map(|row| row.how.as_str()))
            .any(|h| h == "wall.hide <id…>"));
    }

    // ── Port of verb assertions in tools/wall-settings.test.mjs ──────────────

    #[test]
    fn snap_grid_config_config_find_and_settings_panel_verbs_match_js() {
        let mut r = wall_router();
        assert_eq!(r.execute(["wall.snap"]).text, "OK: snap off");
        assert_eq!(r.execute(["wall.snap", "on"]).text, "OK: snap on");
        assert_eq!(r.execute(["wall.grid", "off"]).text, "OK: grid hidden");
        assert!(r
            .execute(["wall.grid", "maybe"])
            .text
            .starts_with("ERR: takes toggle|on|off"));
        assert_eq!(
            r.execute(["wall.config", "background", "#203040"]).text,
            "OK: background #203040"
        );
        assert!(r
            .execute(["wall.config", "gridMinor", "-2"])
            .text
            .starts_with("ERR: gridMinor"));
        assert_eq!(
            r.execute(["wall.config", "background", "default"]).text,
            "OK: background #07080b"
        );

        let found = r.execute(["wall.config.find", "major"]);
        assert_eq!(
            found.data.unwrap()["sections"],
            json!([{ "id": "canvas", "keys": ["gridMajorEvery", "gridMinPx", "gridMajorColor"] }])
        );
        assert!(r
            .execute(["wall.config.find", "zebra"])
            .text
            .contains("no knob matches"));

        assert_eq!(
            r.execute(["wall.settings"]).text,
            "OK: settings open, float"
        );
        assert_eq!(
            r.execute(["wall.settings", "right"]).text,
            "OK: settings open, right"
        );
        assert_eq!(
            r.execute(["wall.settings.collapse", "groups"]).text,
            "OK: groups folded"
        );
        assert!(r
            .execute(["wall.settings.collapse", "nope"])
            .text
            .starts_with("ERR: no section 'nope'"));
        assert_eq!(
            r.execute(["wall.settings", "close"]).text,
            "OK: settings closed"
        );
    }

    // ── Port of verb assertions in tools/wall-menu.test.mjs ──────────────────

    #[test]
    fn menu_select_all_fit_and_spawn_verbs_match_js() {
        let mut r = wall_router();
        r.context.add_term("t1", false);
        r.context.add_term("t2", true);
        let gid = r.context.group_create(&["t1".into()]).unwrap();
        assert_eq!(gid, "g-1");

        let m1 = r.execute(["wall.menu", "terminal", "t1"]);
        assert!(m1.text.starts_with("OK"));
        let menu = r.context.menu.as_ref().unwrap();
        assert_eq!(
            menu.target,
            MenuTarget::Terminal {
                id: "t1".into(),
                part: "body".into()
            }
        );
        assert_eq!(menu.at, Point::new(112.0, 62.0));

        r.execute(["wall.menu", "canvas"]);
        let menu = r.context.menu.as_ref().unwrap();
        assert_eq!(menu.target, MenuTarget::Canvas);
        assert_eq!(menu.at, Point::new(400.0, 300.0));

        r.execute(["wall.menu", "group", "g-1", "5", "6"]);
        assert_eq!(r.context.menu.as_ref().unwrap().at, Point::new(5.0, 6.0));

        assert!(r
            .execute(["wall.menu", "terminal", "t2"])
            .text
            .contains("ERR: terminal 't2' is hidden"));
        assert!(r
            .execute(["wall.menu", "terminal", "zz"])
            .text
            .contains("ERR: no terminal 'zz'"));
        assert!(r
            .execute(["wall.menu", "nowhere"])
            .text
            .contains("ERR: the menu opens on terminal|group|canvas"));
        assert!(r.execute(["wall.menu", "close"]).text.starts_with("OK"));
        assert!(r.context.menu.is_none());

        r.execute(["wall.select", "all"]);
        assert_eq!(r.context.selection, vec!["t1".to_string()]);
        assert!(r.execute(["wall.fit"]).text.starts_with("OK"));
        assert_eq!(r.context.fits, 1);
        assert!(r
            .execute(["wall.spawn", "x"])
            .text
            .contains("ERR: x takes a number"));
    }

    // ── Port of copy / paste verb assertions in tools/wall-select.test.mjs ───

    #[test]
    fn copy_and_paste_verbs_and_clipboard_refusals_match_js() {
        let mut r = wall_router();
        r.context.add_term("t", false);
        r.context.add_term("u", false);
        r.context.terms.get_mut("t").unwrap().selected_text = "make test".into();
        r.context.focused_id = Some("t".into());

        let cp = r.execute(["wall.copy"]);
        assert_eq!(cp.text, "OK: copied 9 characters from t");
        assert_eq!(r.context.clipboard, "make test");

        r.context.clipboard = "git status".into();
        let ps = r.execute(["wall.paste", "t"]);
        assert!(ps.text.starts_with("OK: pasted 10 characters into t"));

        r.context.selection_clipboard = "echo sel".into();
        let ps_sel = r.execute(["wall.paste", "selection"]);
        assert!(ps_sel
            .text
            .starts_with("OK: pasted 8 characters into t from the selection clipboard"));
        assert_eq!(
            r.context.terms["t"].pasted,
            vec!["git status".to_string(), "echo sel".to_string()]
        );

        assert_eq!(
            r.execute(["wall.copy", "u"]).text,
            "ERR: nothing is selected in u"
        );
        assert_eq!(
            r.execute(["wall.copy", "nope"]).text,
            "ERR: no terminal 'nope'"
        );

        r.context.clipboard_err = Some(
            "the browser refused the clipboard (NotAllowedError: Write permission denied.)".into(),
        );
        let refused_copy = r.execute(["wall.copy", "t"]);
        assert!(refused_copy
            .text
            .starts_with("ERR: the browser refused the clipboard (NotAllowedError:"));
        assert!(r
            .context
            .notices
            .last()
            .unwrap()
            .starts_with("copy: the browser refused the clipboard"));

        r.context.clipboard_err = Some("the browser refused to read the clipboard".into());
        let refused_paste = r.execute(["wall.paste", "t"]);
        assert!(refused_paste
            .text
            .starts_with("ERR: the browser refused to read the clipboard"));
        assert!(r.context.notices.last().unwrap().starts_with("paste:"));
    }

    // ── Port of fullscreen & focus-history verb assertions (wall-fullscreen.test.mjs) ──

    #[test]
    fn fullscreen_maximize_text_and_focus_history_verbs() {
        let mut r = wall_router();
        r.context.add_term("a", false);
        r.context.add_term("b", false);
        let gid = r.context.group_create(&["a".into(), "b".into()]).unwrap();
        r.context.focused_id = Some("a".into());
        r.context.focus_history = vec!["a".into(), "c".into(), "d".into()];
        r.context.focus_index = 2;

        assert_eq!(
            r.execute(["wall.focus.history", "back"]).data.unwrap()["id"],
            json!("c")
        );
        assert_eq!(
            r.execute(["wall.focus.history", "forward"]).data.unwrap()["id"],
            json!("d")
        );

        // Focused 'a' in a two-member column: fullscreen is 'a' alone.
        r.context.focused_id = Some("a".into());
        let solo = r.execute(["wall.fullscreen", "toggle"]);
        assert_eq!(solo.text, "OK: fullscreen a: 18.0 px a row");
        assert_eq!(r.context.fullscreen.mode, "single");
        assert!(r
            .execute(["wall.fullscreen", "on", &gid])
            .text
            .contains("wall.maximize"));
        assert_eq!(
            r.execute(["wall.fullscreen", "toggle"]).text,
            "OK: fullscreen off"
        );

        // Maximize: the column; fullscreen from it remembers it, and goes back.
        let max = r.execute(["wall.maximize", "toggle"]);
        assert_eq!(max.text, format!("OK: maximized {gid}: 18.0 px a row"));
        assert!(r.context.fullscreen.maximized);
        let zoom = r.execute(["wall.fullscreen", "toggle"]);
        assert_eq!(zoom.text, "OK: fullscreen a: 18.0 px a row");
        assert_eq!(
            r.context.fullscreen.return_group.as_deref(),
            Some(gid.as_str())
        );

        let text_up = r.execute(["wall.fullscreen.text", "bigger"]);
        assert_eq!(text_up.text, "OK: fullscreen text 19.8 px a row");

        let back = r.execute(["wall.fullscreen", "toggle"]);
        assert_eq!(back.text, format!("OK: maximized {gid}: 18.0 px a row"));
        let off = r.execute(["wall.maximize", "toggle"]);
        assert_eq!(off.text, "OK: fullscreen off");
        assert!(!r.context.fullscreen.active);

        // A lone terminal maximizes alone; `off` with nothing maximized is a no-op.
        r.context.add_term("c", false);
        r.context.focused_id = Some("c".into());
        assert_eq!(
            r.execute(["wall.maximize", "on"]).text,
            "OK: maximized c: 18.0 px a row"
        );
        r.execute(["wall.maximize", "off"]);
        assert!(!r.context.fullscreen.active);
        assert!(r
            .execute(["wall.maximize", "sideways"])
            .text
            .starts_with("ERR"));
    }

    #[test]
    fn column_tabs_toggles_the_focused_terminals_column_and_nest_is_refused() {
        let mut r = wall_router();
        r.context.add_term("a", false);
        r.context.add_term("b", false);
        r.context.add_term("c", false);
        let gid = r.context.group_create(&["a".into(), "b".into()]).unwrap();
        r.context.focused_id = Some("b".into());
        assert_eq!(
            r.execute(["wall.column.tabs", "toggle"]).text,
            format!("OK: {gid} is tabs")
        );
        assert_eq!(r.context.groups[&gid].layout, "tabs");
        assert_eq!(
            r.execute(["wall.column.tabs", "toggle", &gid]).text,
            format!("OK: {gid} is stack")
        );
        r.execute(["wall.column.tabs", "on", "a"]);
        assert_eq!(r.context.groups[&gid].layout, "tabs");
        r.context.focused_id = Some("c".into());
        assert!(r
            .execute(["wall.column.tabs"])
            .text
            .contains("'c' is in no column"));
        assert!(r
            .execute(["wall.group.layout", &gid, "tile"])
            .text
            .contains("'stack' or 'tabs'"));
        let g2 = r.context.group_create(&["c".into()]).unwrap();
        assert!(r
            .execute(["wall.group.nest", &g2, &gid])
            .text
            .contains("one level deep"));
        // Named instead, a group gives its terminals: no nesting.
        r.execute(["wall.group.add", &gid, &g2]);
        assert_eq!(r.context.groups[&gid].members, ["a", "b", "c"]);
    }

    // ── Port of bus, attach, agent-view & token verb assertions ──────────────

    #[test]
    fn bus_attach_agent_view_and_token_verbs_match_js() {
        let mut r = wall_router();
        r.context.add_term("t1", false);
        r.context.focused_id = Some("t1".into());

        // wall.bus before snapshot refuses with reason, then lists hosts and agents once up.
        assert_eq!(
            r.execute(["wall.bus"]).text,
            "ERR: no agents: not connected to the agent bus"
        );
        r.context.bus = BusView {
            snapshot_host: Some("laptop-2".into()),
            reason: String::new(),
            hosts: vec![BusHostGroup {
                host: "laptop-2".into(),
                agents: vec![
                    BusAgentEntry {
                        name: "local-agy".into(),
                        target: "local-agy@laptop-2".into(),
                        status: Some("waiting".into()),
                        end_reason: None,
                        detail: Some("prompt".into()),
                        attached: Some(true),
                    },
                    BusAgentEntry {
                        name: "dead-agy".into(),
                        target: "dead-agy@laptop-2".into(),
                        status: Some("ended".into()),
                        end_reason: Some("gone".into()),
                        detail: None,
                        attached: Some(false),
                    },
                ],
            }],
            stale: None,
        };

        let attach_local = r.execute(["wall.attach", "local-agy"]);
        assert_eq!(attach_local.text, "OK: gx-local-agy attaches to local-agy");
        let attach_again = r.execute(["wall.attach", "local-agy"]);
        assert_eq!(
            attach_again.text,
            "OK: revealed gx-local-agy, attached to local-agy"
        );
        let attach_dead = r.execute(["wall.attach", "dead-agy@laptop-2"]);
        assert!(attach_dead
            .text
            .contains("ERR: 'dead-agy@laptop-2' has no live session to attach to"));
        assert!(r
            .context
            .notices
            .last()
            .unwrap()
            .starts_with("attach: 'dead-agy@laptop-2'"));

        let bus_list = r.execute(["wall.bus"]);
        assert!(bus_list
            .text
            .contains("local-agy@laptop-2 waiting · prompt · on gx-local-agy"));
        assert!(bus_list
            .text
            .contains("dead-agy@laptop-2 ended (gone) · no live session"));
        assert!(
            !bus_list.text.contains("last seen"),
            "a live list says nothing of when: {}",
            bus_list.text
        );

        // The feed down: the same list, headed by when it was last seen and why.
        r.context.bus.stale = Some(crate::sidebar::BusStale {
            since_ms: 1_795_000_000_000,
            clock: "14:32".into(),
        });
        r.context.bus.reason = "`agent export --follow` exited with exit status: 1".into();
        let stale_list = r.execute(["wall.bus"]);
        assert!(
            stale_list.text.starts_with(
                "agents: last seen 14:32 (the agents feed is down: `agent export --follow` exited with exit status: 1)\n"
            ),
            "{}",
            stale_list.text
        );
        assert!(stale_list
            .text
            .contains("local-agy@laptop-2 waiting · prompt · on gx-local-agy"));
        assert_eq!(stale_list.data.as_ref().unwrap()["stale"]["clock"], "14:32");
        r.context.bus.stale = None;
        r.context.bus.reason = String::new();
        assert!(r.execute(["wall.bus"]).data.unwrap()["stale"].is_null());

        // wall.agent* verbs (wall-agent-view.test.mjs)
        r.context.focused_id = Some("t1".into());
        assert_eq!(
            r.execute(["wall.agent"]).text,
            "OK: agent view on t1: open (right) · session sess-1"
        );
        assert_eq!(
            r.execute(["wall.agent.jump", "t1", "t-read"]).text,
            "OK: t1 jumped to t-read (offset 56)"
        );
        assert_eq!(
            r.execute(["wall.agent.jump", "t1", "live"]).text,
            "OK: t1 scrolled to live"
        );
        r.context.terms.get_mut("t1").unwrap().alt_screen = true;
        assert!(r
            .execute(["wall.agent.jump", "t1", "t-read"])
            .text
            .contains("alternate screen"));
        r.context.terms.get_mut("t1").unwrap().alt_screen = false;

        assert_eq!(
            r.execute(["wall.agent.show", "t1", "t-read", "on"]).text,
            "OK: expanded t-read on t1"
        );
        assert_eq!(
            r.execute(["wall.agent.show", "t1", "t-read", "full"]).text,
            "OK: expanded full body of t-read on t1"
        );
        assert_eq!(
            r.execute(["wall.agent.collapse", "t1", "all"]).text,
            "OK: collapsed 0 event(s) on t1"
        );
        assert_eq!(
            r.execute(["wall.agent.expand", "t1", "tools"]).text,
            "OK: expanded 1 event(s) on t1"
        );
        assert_eq!(
            r.execute(["wall.agent.earlier", "t1"]).text,
            "OK: loaded 1 earlier event(s) on t1"
        );
        assert_eq!(
            r.execute(["wall.agent.side", "t1", "left"]).text,
            "OK: agent view on t1: left"
        );
        assert_eq!(
            r.execute(["wall.agent.filter", "t1", "only", "tools"]).text,
            "OK: agent view filter on t1 updated"
        );
        assert_eq!(
            r.execute(["wall.agent", "t1", "close"]).text,
            "OK: agent view on t1: closed"
        );

        // wall.token + relay-auth.test.mjs endpoint / cross-port / cross-host / secret checks
        let ok_tok = r.execute([
            "wall.token",
            "http://localhost:5180/?relay=8080#token=good_tok_1",
        ]);
        assert_eq!(ok_tok.text, "OK: relay token updated; reconnecting");
        assert_eq!(r.context.relay_token.as_deref(), Some("good_tok_1"));

        let wrong_port = r.execute([
            "wall.token",
            "http://localhost:8182/#token=wrong_port_tok_666",
        ]);
        assert!(wrong_port.is_err());
        assert!(!wrong_port.text.contains("wrong_port_tok_666"));
        assert_eq!(r.context.relay_token.as_deref(), Some("good_tok_1"));

        let wrong_host = r.execute([
            "wall.token",
            "http://other.example:8080/#token=wrong_host_tok_777",
        ]);
        assert!(wrong_host.is_err());
        assert!(!wrong_host.text.contains("wrong_host_tok_777"));

        let query_leak = r.execute(["wall.token", "http://localhost:8080/?token=leak_secret_999"]);
        assert!(query_leak.is_err());
        assert!(!query_leak.text.contains("leak_secret_999"));
    }

    #[test]
    fn group_list_sidebar_and_status_verbs_match_js() {
        let mut r = wall_router();
        r.context.add_term("a", false);
        r.context.add_term("b", false);
        r.context.add_term("c", true);
        r.context.selection = vec!["a".into(), "b".into()];

        let g = r.execute(["wall.group"]);
        assert_eq!(g.text, "OK: g-1 \"group 1\" gathers a, b");
        assert!(r.context.selection.is_empty());

        assert_eq!(
            r.execute(["wall.group.layout", "g-1", "tabs"]).text,
            "OK: g-1 is tabs"
        );
        assert_eq!(
            r.execute(["wall.group.bars", "g-1"]).text,
            "OK: g-1 bars shown"
        );
        assert_eq!(
            r.execute(["wall.pane.move", "down", "a"]).text,
            "OK: a traded places with b"
        );
        assert_eq!(
            r.execute(["wall.sidebar.collapse", "g-1"]).text,
            "OK: g-1 folded"
        );
        assert_eq!(
            r.execute(["wall.status", "float", "10", "20"]).text,
            "OK: status window open, float · termd ok"
        );
        assert_eq!(
            r.execute(["wall.status.dismiss"]).text,
            "OK: no termd-lost notice to dismiss"
        );

        let list = r.execute(["wall.list"]);
        assert!(list.text.contains("g-1 \"group 1\""));
        assert!(list.text.contains("ungrouped\n  c (hidden) \"c\""));
    }

    #[test]
    fn sidebar_mode_is_a_verb_that_leaves_the_placement_alone() {
        let mut r = wall_router();
        assert_eq!(
            r.execute(["wall.sidebar", "left"]).text,
            "OK: sidebar open, left"
        );

        // Asked with no word, it reports; a store with no mode lists by group.
        let asked = r.execute(["wall.sidebar", "mode"]);
        assert_eq!(asked.text, "OK: sidebar lists by group");

        let host = r.execute(["wall.sidebar", "mode", "host"]);
        assert_eq!(host.text, "OK: sidebar lists by host");
        assert_eq!(host.data.as_ref().unwrap()["sidebar"]["mode"], "host");
        let now = r.context.panel(PanelKind::Sidebar);
        assert_eq!(now.mode.as_deref(), Some("host"));
        assert!(now.open, "choosing a mode neither opens nor closes it");
        assert_eq!(now.side, "left");

        assert_eq!(
            r.execute(["wall.sidebar", "mode", "toggle"]).text,
            "OK: sidebar lists by group"
        );
        assert_eq!(
            r.execute(["wall.sidebar", "mode", "toggle"]).text,
            "OK: sidebar lists by host"
        );
        assert_eq!(
            r.execute(["wall.sidebar", "mode", "group"]).text,
            "OK: sidebar lists by group"
        );
        assert_eq!(
            r.context.panel(PanelKind::Sidebar).mode.as_deref(),
            Some("group")
        );

        let bad = r.execute(["wall.sidebar", "mode", "colour"]);
        assert!(
            bad.text
                .contains("the sidebar lists by group|host (or toggle), not 'colour'"),
            "{}",
            bad.text
        );
        assert_eq!(
            r.context.panel(PanelKind::Sidebar).mode.as_deref(),
            Some("group")
        );

        // Closing and reopening keeps it.
        r.execute(["wall.sidebar", "mode", "host"]);
        r.execute(["wall.sidebar", "close"]);
        r.execute(["wall.sidebar", "open"]);
        assert_eq!(
            r.context.panel(PanelKind::Sidebar).mode.as_deref(),
            Some("host")
        );
    }

    #[test]
    fn the_menu_opens_on_a_sidebar_row_and_attach_can_open_the_agent_view_too() {
        let mut r = wall_router();
        r.context.add_term("t1", false);
        r.context.add_term("t2", true);

        // A terminal's row, by its id, where the pointer is; the target
        // says it is the row, which a hidden terminal has too.
        let row = r.execute(["wall.menu", "row", "t2", "40", "300"]);
        assert_eq!(row.text, "OK: menu on row t2 at (40, 300)");
        let menu = r.context.menu.as_ref().unwrap();
        assert_eq!(
            menu.target,
            MenuTarget::Terminal {
                id: "t2".into(),
                part: "row".into()
            }
        );
        assert_eq!(menu.at, Point::new(40.0, 300.0));

        // An agent's row, by its name.
        let agent = r.execute(["wall.menu", "agent", "probe@laptop-2", "50", "360"]);
        assert_eq!(agent.text, "OK: menu on agent probe@laptop-2 at (50, 360)");
        assert_eq!(
            r.context.menu.as_ref().unwrap().target,
            MenuTarget::Agent {
                target: "probe@laptop-2".into()
            }
        );
        // With no place given, the middle of the view.
        r.execute(["wall.menu", "row", "t1"]);
        assert_eq!(
            r.context.menu.as_ref().unwrap().at,
            Point::new(400.0, 300.0)
        );

        for (line, why) in [
            ("wall.menu row", "name a terminal"),
            ("wall.menu agent", "name an agent"),
            (
                "wall.menu sidebar",
                "the menu opens on terminal|group|canvas|row|agent (or close), not 'sidebar'",
            ),
        ] {
            let reply = r.execute(line);
            assert!(
                reply.is_err() && reply.text.contains(why),
                "{line}: {}",
                reply.text
            );
        }

        // `view` after the agent opens the Agent View of the terminal the
        // attach reveals or opens.
        let first = r.execute(["wall.attach", "local-agy"]);
        assert_eq!(first.text, "OK: gx-local-agy attaches to local-agy");
        assert!(!r
            .context
            .agent_open
            .get("gx-local-agy")
            .is_some_and(|v| v.0));
        let again = r.execute(["wall.attach", "local-agy", "view"]);
        assert_eq!(
            again.text,
            "OK: revealed gx-local-agy, attached to local-agy, with its agent view"
        );
        assert!(r.context.agent_open["gx-local-agy"].0);
        let bad = r.execute(["wall.attach", "local-agy", "big"]);
        assert!(
            bad.text
                .contains("attach takes an agent, then `view` or nothing, not 'big'"),
            "{}",
            bad.text
        );
    }

    #[test]
    fn the_settings_window_shows_the_section_it_is_told_to_and_says_which() {
        // The verb's ids are the schema's, in its order.
        let schema: Vec<&str> = crate::settings::SECTIONS.iter().map(|s| s.id).collect();
        assert_eq!(SETTINGS_SECTION_IDS, schema.as_slice());

        let mut r = wall_router();
        // Until one is chosen it shows the first.
        let asked = r.execute(["wall.settings", "section"]);
        assert_eq!(asked.text, "OK: settings shows terminals");
        assert_eq!(r.context.panel(PanelKind::Settings).section, None);

        let text = r.execute(["wall.settings", "section", "text"]);
        assert_eq!(text.text, "OK: settings shows text");
        assert_eq!(text.data.unwrap()["section"], json!("text"));
        assert_eq!(
            r.context.panel(PanelKind::Settings).section.as_deref(),
            Some("text")
        );
        // Choosing a section does not open the window, and closing it keeps
        // the choice.
        assert!(!r.context.panel(PanelKind::Settings).open);
        r.execute(["wall.settings", "open"]);
        r.execute(["wall.settings", "close"]);
        assert_eq!(
            r.execute(["wall.settings", "section"]).text,
            "OK: settings shows text"
        );

        // A name that is no section (one from before the regrouping) is
        // refused with the ones there are.
        let bad = r.execute(["wall.settings", "section", "menu"]);
        assert!(bad.is_err());
        assert!(
            bad.text.contains(
                "no section 'menu' (sections: terminals, text, canvas, groups, fullscreen, selection, input, agent, status)"
            ),
            "{}",
            bad.text
        );
        assert_eq!(
            r.context.panel(PanelKind::Settings).section.as_deref(),
            Some("text")
        );
    }

    #[test]
    fn panels_take_a_docked_width_and_a_floating_size_and_refuse_what_is_out_of_range() {
        let mut r = wall_router();
        let size = |r: &CommandRouter<FakeWall>, kind| r.context.panel(kind).size;

        // A docked width: said in the reply while the panel is docked, and
        // kept when it floats or closes.
        assert_eq!(
            r.execute(["wall.sidebar", "right"]).text,
            "OK: sidebar open, right"
        );
        let wide = r.execute(["wall.sidebar", "width", "320"]);
        assert_eq!(wide.text, "OK: sidebar open, right, 320 px wide");
        assert_eq!(
            wide.data.unwrap()["sidebar"]["size"],
            json!({ "dockWidth": 320.0 })
        );
        assert_eq!(size(&r, PanelKind::Sidebar).dock_width, Some(320.0));
        assert_eq!(
            r.execute(["wall.sidebar", "float"]).text,
            "OK: sidebar open, float"
        );
        assert_eq!(
            r.execute(["wall.sidebar", "close"]).text,
            "OK: sidebar closed"
        );
        assert_eq!(
            r.execute(["wall.sidebar", "left"]).text,
            "OK: sidebar open, left, 320 px wide"
        );
        // Sizing a panel does not open it.
        r.execute(["wall.help", "close"]);
        assert_eq!(
            r.execute(["wall.help", "width", "500"]).text,
            "OK: help closed"
        );
        assert_eq!(size(&r, PanelKind::Help).dock_width, Some(500.0));

        // A floating size: a width alone, then both; a later width alone
        // keeps the height.
        r.execute(["wall.settings", "float"]);
        assert_eq!(
            r.execute(["wall.settings", "size", "700"]).text,
            "OK: settings open, float, 700 px wide"
        );
        assert_eq!(
            r.execute(["wall.settings", "size", "760", "540"]).text,
            "OK: settings open, float, 760 x 540"
        );
        assert_eq!(
            r.execute(["wall.settings", "size", "800"]).text,
            "OK: settings open, float, 800 x 540"
        );
        // The docked width is its own: untouched by the floating size.
        assert_eq!(size(&r, PanelKind::Settings).dock_width, None);
        assert_eq!(
            r.execute(["wall.settings", "right"]).text,
            "OK: settings open, right"
        );

        // `default` puts each back.
        assert_eq!(
            r.execute(["wall.sidebar", "width", "default"]).text,
            "OK: sidebar open, left"
        );
        assert_eq!(size(&r, PanelKind::Sidebar), PanelSize::default());
        r.execute(["wall.settings", "float"]);
        assert_eq!(
            r.execute(["wall.settings", "size", "default"]).text,
            "OK: settings open, float"
        );
        assert_eq!(size(&r, PanelKind::Settings), PanelSize::default());

        // Refused naming the panel and what it takes; nothing changes.
        for (line, why) in [
            (
                "wall.sidebar width 50",
                "the sidebar docks 180 to 1600 px wide, not 50",
            ),
            (
                "wall.sidebar width",
                "width takes a number of px, or default",
            ),
            (
                "wall.sidebar width wide",
                "width takes a number, not 'wide'",
            ),
            (
                "wall.status size 10",
                "the status window floats 300 to 4000 px wide, not 10",
            ),
            (
                "wall.status size 500 5",
                "the status window floats 120 to 4000 px tall, not 5",
            ),
            (
                "wall.status size",
                "size takes a width and a height in px, or default",
            ),
            (
                "wall.help tall",
                "the help takes toggle|open|close|left|right|float|width|size, not 'tall'",
            ),
        ] {
            let reply = r.execute(line);
            assert!(reply.is_err(), "{line:?} was taken: {}", reply.text);
            assert!(reply.text.contains(why), "{line:?}: {}", reply.text);
        }
        assert_eq!(size(&r, PanelKind::Sidebar), PanelSize::default());
        assert_eq!(size(&r, PanelKind::Status), PanelSize::default());

        // The palette has a size and no dock.
        assert_eq!(
            r.execute(["wall.palette", "size", "720", "480"]).text,
            "OK: palette 720 x 480"
        );
        assert_eq!(r.context.palette_size.float_width, Some(720.0));
        assert!(
            !r.context.palette_open,
            "sizing the palette does not open it"
        );
        assert_eq!(
            r.execute(["wall.palette", "size", "default"]).text,
            "OK: palette its own size"
        );
        assert!(r.context.palette_size.is_default());
        let refused = r.execute(["wall.palette", "size", "100"]);
        assert!(
            refused
                .text
                .contains("the palette floats 320 to 4000 px wide, not 100"),
            "{}",
            refused.text
        );
    }

    #[test]
    fn wall_config_empty_quoted_value_clears_setting_instead_of_reading() {
        let mut r = wall_router();

        // Set a string knob to a non-empty value via a raw verb line.
        let set_bot = r.execute("wall.config focusForBot helper-bot");
        assert!(!set_bot.is_err(), "{}", set_bot.text);
        assert_eq!(set_bot.data.unwrap()["focusForBot"], json!("helper-bot"));

        // A typo with an unclosed quote fails loud and leaves the setting untouched.
        let unclosed_cfg = r.execute("wall.config focusForBot \"");
        assert_eq!(unclosed_cfg.text, "ERR: unclosed quote");
        assert_eq!(
            r.execute("wall.config focusForBot").data.unwrap()["focusForBot"],
            json!("helper-bot")
        );

        // Clearing via `""` must WRITE an empty string rather than reading back `helper-bot`.
        let clear_bot = r.execute("wall.config focusForBot \"\"");
        assert!(!clear_bot.is_err(), "{}", clear_bot.text);
        assert_eq!(clear_bot.data.unwrap()["focusForBot"], json!(""));
        let read_bot = r.execute("wall.config focusForBot");
        assert!(!read_bot.is_err(), "{}", read_bot.text);
        assert_eq!(read_bot.data.unwrap()["focusForBot"], json!(""));

        // A knob that refuses empty strings (`selectionForeground`) now rejects `""` instead of
        // silently turning the edit into a read.
        let set_fg = r.execute("wall.config selectionForeground #112233");
        assert!(!set_fg.is_err(), "{}", set_fg.text);
        let clear_fg = r.execute("wall.config selectionForeground \"\"");
        assert!(
            clear_fg.is_err() && clear_fg.text.contains("not ''"),
            "expected validation refusal for empty selectionForeground, got: {}",
            clear_fg.text
        );
        assert_eq!(
            r.execute("wall.config selectionForeground").data.unwrap()["selectionForeground"],
            json!("#112233")
        );

        // Non-empty quoted values (including UTF-8 and escaped quotes) still write verbatim, and
        // `""` clears `selectionWordChars` to an empty string.
        let set_wc = r.execute("wall.config selectionWordChars \"日本語\\\"_-\"");
        assert!(!set_wc.is_err(), "{}", set_wc.text);
        assert_eq!(
            set_wc.data.unwrap()["selectionWordChars"],
            json!("日本語\"_-")
        );
        let clear_wc = r.execute("wall.config selectionWordChars \"\"");
        assert!(!clear_wc.is_err(), "{}", clear_wc.text);
        assert_eq!(clear_wc.data.unwrap()["selectionWordChars"], json!(""));
        assert_eq!(
            r.execute("wall.config selectionWordChars").data.unwrap()["selectionWordChars"],
            json!("")
        );
    }
}
