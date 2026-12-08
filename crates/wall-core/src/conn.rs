//! Per-panel connection state ([`PanelConnState`]) shared between `term-session`,
//! `wall-core`, and every renderer (wgpu and Makepad).
//!
//! Leaving [`PanelConnState::Live`] clears stale cells completely (no ghost of old text);
//! returning to `Live` swaps in an authoritative `REPAINT` atomically.

use serde::{Deserialize, Serialize};

/// Subscription ownership role of a mounted terminal panel (`g3d-termd` `Role`).
///
/// Kept in `wall-core` so resize/layout rules stay free of transport types and portable to Makepad.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PanelRole {
    /// This wall owns the PTY size and may update its model grid immediately when asking to resize.
    #[default]
    Own,
    /// Attached non-owner (`agents` extra-ns or remote bus terminal): `wall-core` never mutates
    /// `cols`/`rows` optimistically; an explicit resize asks the host to `take` then `resize` and
    /// follows `termd`'s confirmed `EVENT size`.
    Attach,
    /// Read-only watcher: never takes ownership or resizes.
    Watch,
}

impl PanelRole {
    pub const fn is_owner(self) -> bool {
        matches!(self, Self::Own)
    }
}

/// Active PTY owner metadata projected onto `wall-core` from `g3d-termd` 1.9 `EVENT owner`.
#[derive(Clone, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct PanelOwnerInfo {
    pub conn: u64,
    #[serde(default)]
    pub client: String,
    #[serde(default)]
    pub transient: bool,
}

impl PanelOwnerInfo {
    /// Short human-facing device/client label stripped of rmuxai transport prefixes
    /// (e.g. `"rmuxai-input/phone-a"` -> `"phone-a"`).
    pub fn display_label(&self) -> &str {
        strip_client_transport_prefix(&self.client)
    }
}

/// Most recent interactive writer metadata projected onto `wall-core` from `g3d-termd` 1.9
/// `EVENT writer`.
#[derive(Clone, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct PanelWriterInfo {
    pub conn: u64,
    #[serde(default)]
    pub client: String,
}

impl PanelWriterInfo {
    /// Short human-facing device/client label stripped of rmuxai transport prefixes.
    pub fn display_label(&self) -> &str {
        strip_client_transport_prefix(&self.client)
    }
}

fn strip_client_transport_prefix(client: &str) -> &str {
    let trimmed = client.trim();
    for prefix in [
        "rmuxai-input/",
        "rmuxai-screen/",
        "rmuxai-attach/",
        "rmuxai-auto/",
    ] {
        if let Some(rest) = trimmed.strip_prefix(prefix) {
            let rest = rest.trim();
            if !rest.is_empty() {
                return rest;
            }
        }
    }
    trimmed
}

/// Compact title-bar ownership badge projected onto [`crate::wall::TitleBarFrame`]
/// whenever a `Live` panel is not owned by this wall (`role != PanelRole::Own`).
///
/// Computed purely in `wall-core` so every frontend (`wall-render`, Makepad, etc.)
/// shows identical copy (`"48×28 · device"`, `"127×40 · shared"`) and Take hit semantics.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PanelOwnerBadge {
    /// Formatted badge text (e.g. `"48×28 · device"` or `"127×40 · shared"`).
    pub text: String,
    /// Active live PTY dimensions rendered inside the panel.
    pub pty_cols: u32,
    pub pty_rows: u32,
    /// Current owner's display label when known (`None` when vacant or unknown).
    pub owner_label: Option<String>,
    /// Whether the active owner holds a transient lease (`true`) vs durable (`false`).
    pub owner_transient: bool,
    /// Whether clicking the badge can take durable ownership (`role == PanelRole::Attach`).
    pub can_take: bool,
    /// Whether this viewer is read-only (`role == PanelRole::Watch`).
    pub read_only: bool,
}

impl PanelOwnerBadge {
    /// Builds the non-owner title-bar badge for a live non-owner panel, or `None` when
    /// the panel is owned by this wall or non-`Live`.
    pub fn for_panel(
        live: bool,
        role: PanelRole,
        pty_cols: u32,
        pty_rows: u32,
        owner: Option<&PanelOwnerInfo>,
    ) -> Option<Self> {
        if !live || role.is_owner() {
            return None;
        }
        let owner_label = owner
            .map(PanelOwnerInfo::display_label)
            .filter(|s| !s.is_empty())
            .map(str::to_owned);
        let owner_transient = owner.is_some_and(|o| o.transient);
        let read_only = role == PanelRole::Watch;
        let text = if read_only {
            match owner_label.as_deref() {
                Some(label) => format!("{pty_cols}×{pty_rows} · {label} · read-only"),
                None => format!("{pty_cols}×{pty_rows} · read-only"),
            }
        } else {
            let suffix = owner_label.as_deref().unwrap_or("shared");
            format!("{pty_cols}×{pty_rows} · {suffix}")
        };
        Some(Self {
            text,
            pty_cols,
            pty_rows,
            owner_label,
            owner_transient,
            can_take: role == PanelRole::Attach,
            read_only,
        })
    }
}

/// Pending 2-step confirmation shown when the user tries to resize a non-owner panel that
/// is actively owned by another device (or whose `if_vacant: true` take was refused with
/// `code: "owned"`). Zero timers: remains until confirmed, cancelled, ownership vacates or
/// transfers to this wall, or the panel leaves `Live`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ResizeTakeConfirm {
    pub terminal_id: String,
    pub cols: u32,
    pub rows: u32,
    pub owner: PanelOwnerInfo,
    /// Prompt copy: `"Owned by <device> · Take & resize?"`.
    pub prompt: String,
}

impl ResizeTakeConfirm {
    pub fn new(
        terminal_id: impl Into<String>,
        cols: u32,
        rows: u32,
        owner: PanelOwnerInfo,
    ) -> Self {
        let prompt = Self::format_prompt(&owner);
        Self {
            terminal_id: terminal_id.into(),
            cols,
            rows,
            owner,
            prompt,
        }
    }

    pub fn format_prompt(owner: &PanelOwnerInfo) -> String {
        let label = owner.display_label();
        let who = if label.is_empty() {
            "another viewer"
        } else {
            label
        };
        format!("Owned by {who} · Take & resize?")
    }
}

/// Reason a resize or `if_vacant` take request was refused by `g3d-termd` / `mux`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ResizeRejectReason {
    NotOwner,
    TooLarge,
    Owned(Option<PanelOwnerInfo>),
    ReadOnly,
}

/// Why a panel's transport is currently reconnecting.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ReconnectReason {
    TermdRestart,
    HostOffline,
    #[serde(rename = "bus_down", alias = "bus_dropped")]
    BusDropped,
    Waking,
    NetworkChanged,
}

impl ReconnectReason {
    /// Parses the wire `reason` string from `EVENT link { state: "reconnecting" }`.
    /// Unknown reasons map to [`Self::BusDropped`] for forward compatibility.
    pub fn from_wire(reason: Option<&str>) -> Self {
        match reason {
            Some("termd_restart") => Self::TermdRestart,
            Some("host_offline") => Self::HostOffline,
            Some("bus_down" | "bus_dropped") => Self::BusDropped,
            Some("waking" | "wake") => Self::Waking,
            Some("network_changed" | "network") => Self::NetworkChanged,
            _ => Self::BusDropped,
        }
    }

    pub const fn as_str(self) -> &'static str {
        match self {
            Self::TermdRestart => "termd_restart",
            Self::HostOffline => "host_offline",
            Self::BusDropped => "bus_down",
            Self::Waking => "waking",
            Self::NetworkChanged => "network_changed",
        }
    }
}

/// Why a panel's transport cannot recover automatically without operator or daemon intervention.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum LostReason {
    BrainFailed,
    HolderLost,
    NamespaceReset,
    HostUnreachable,
    BridgeFailed,
    Refused,
    Failed,
}

impl LostReason {
    /// Parses the wire `reason` string from `EVENT link { state: "lost" }`.
    /// Unknown reasons map to [`Self::Failed`] for forward compatibility.
    pub fn from_wire(reason: Option<&str>) -> Self {
        match reason {
            Some("brain_failed") => Self::BrainFailed,
            Some("holder_lost") => Self::HolderLost,
            Some("namespace_reset") => Self::NamespaceReset,
            Some("host_unreachable" | "unavailable") => Self::HostUnreachable,
            Some("bridge_failed") => Self::BridgeFailed,
            Some("refused") => Self::Refused,
            _ => Self::Failed,
        }
    }

    pub const fn as_str(self) -> &'static str {
        match self {
            Self::BrainFailed => "brain_failed",
            Self::HolderLost => "holder_lost",
            Self::NamespaceReset => "namespace_reset",
            Self::HostUnreachable => "host_unreachable",
            Self::BridgeFailed => "bridge_failed",
            Self::Refused => "refused",
            Self::Failed => "failed",
        }
    }
}

/// Process exit status attached to a [`PanelConnState::Ended`] panel.
#[derive(Clone, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct PanelExitInfo {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub code: Option<i32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub signal: Option<String>,
}

/// Connection lifecycle state of a mounted terminal panel.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "state", rename_all = "snake_case")]
pub enum PanelConnState {
    /// Connected to a serving daemon/bridge and synced via `REPAINT`/`OUTPUT`.
    Live {
        #[serde(default)]
        instance: String,
        #[serde(default)]
        generation: u64,
    },
    /// Transport interrupted or waking; cells are cleared; automatic reconnect in flight.
    Reconnecting {
        reason: ReconnectReason,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        host: Option<String>,
    },
    /// Link cannot recover automatically without operator or daemon intervention.
    Lost {
        reason: LostReason,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        host: Option<String>,
        #[serde(default)]
        detail: String,
    },
    /// Terminal exited/closed (`Event::Closed`, or `NO_TERMINAL` / `EVENT link ended`).
    Ended {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        exit: Option<PanelExitInfo>,
        /// Unix epoch ms when the terminal ended (from daemon/agent metadata, or discovery time).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        ended_at_ms: Option<u64>,
        /// `true` when exact exit time wasn't recorded and `ended_at_ms` is when reconnect found it gone.
        #[serde(default)]
        ended_at_approx: bool,
        /// Remote panels that exit stay mounted as a cleared `[exited]` card until dismissed.
        #[serde(default)]
        dismissible: bool,
    },
}

impl Default for PanelConnState {
    fn default() -> Self {
        Self::Live {
            instance: String::new(),
            generation: 0,
        }
    }
}

/// Plain-data text and accent tone for a non-`Live` panel overlay or `[exited]` card.
///
/// Computed purely inside `wall-core` so every frontend (wgpu `wall-render`, Makepad, etc.)
/// presents identical copy and tones without duplicating connection-state logic.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PanelConnOverlay {
    pub tone: PanelOverlayTone,
    pub heading: String,
    pub detail: String,
    /// Action label when the card offers an explicit user button (`"Retry"` or `"Dismiss"`).
    pub action: Option<PanelOverlayAction>,
}

/// Accent tone for a panel connection overlay.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum PanelOverlayTone {
    /// Transient reconnect (`#e3b341` amber).
    Amber,
    /// Unrecoverable / brain-failed error (`#e5534b` red).
    Red,
    /// Dismissible exited card (muted slate).
    Muted,
}

/// Explicit user action offered on a non-`Live` panel card (zero timers).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum PanelOverlayAction {
    Retry,
    Dismiss,
}

impl PanelExitInfo {
    /// Compact exit summary (`"code 0"` or `"SIGTERM"`), or `None` when unknown.
    pub fn summary(&self) -> Option<String> {
        if let Some(sig) = self.signal.as_deref().filter(|s| !s.is_empty()) {
            Some(sig.to_owned())
        } else {
            self.code.map(|c| format!("code {c}"))
        }
    }
}

impl PanelConnState {
    pub const fn is_live(&self) -> bool {
        matches!(self, Self::Live { .. })
    }

    /// Daemon brain generation when [`Self::Live`] and known (`> 0`), else `None`.
    pub const fn generation(&self) -> Option<u64> {
        match self {
            Self::Live { generation, .. } if *generation > 0 => Some(*generation),
            _ => None,
        }
    }

    pub const fn is_reconnecting(&self) -> bool {
        matches!(self, Self::Reconnecting { .. })
    }

    pub const fn is_lost(&self) -> bool {
        matches!(self, Self::Lost { .. })
    }

    pub const fn is_ended(&self) -> bool {
        matches!(self, Self::Ended { .. })
    }

    pub const fn is_dismissible_ended(&self) -> bool {
        matches!(
            self,
            Self::Ended {
                dismissible: true,
                ..
            }
        )
    }

    /// Whether closing/dismissing this panel should drop its handle without sending `kill`.
    ///
    /// Local primary terminals in `Reconnecting { host: None }` return `false` because dismissing
    /// them would only cause `termd`'s `status_follow` to immediately re-adopt them once the brain
    /// finishes restarting; remote `Reconnecting { host: Some(_) }` panels can be dismissed to
    /// unsubscribe cleanly.
    pub const fn can_dismiss(&self) -> bool {
        self.is_dismissible_ended()
            || self.is_lost()
            || matches!(self, Self::Reconnecting { host: Some(_), .. })
    }

    /// Compact title-bar status pill when the panel is not [`Self::Live`].
    pub const fn title_pill(&self) -> Option<&'static str> {
        match self {
            Self::Live { .. } => None,
            Self::Reconnecting {
                reason: ReconnectReason::HostOffline,
                ..
            } => Some("offline"),
            Self::Reconnecting { .. } => Some("reconnecting"),
            Self::Lost {
                reason: LostReason::BrainFailed,
                ..
            } => Some("brain failed"),
            Self::Lost { .. } => Some("lost"),
            Self::Ended { .. } => Some("exited"),
        }
    }

    pub fn host(&self) -> Option<&str> {
        match self {
            Self::Reconnecting { host, .. } | Self::Lost { host, .. } => host.as_deref(),
            Self::Live { .. } | Self::Ended { .. } => None,
        }
    }

    /// Formats the centered overlay/card copy for any non-`Live` state.
    ///
    /// `format_clock` formats a Unix epoch millisecond timestamp as a short wall-clock string
    /// (e.g. `"10:42"`); when omitted, UTC `HH:MM` is used so pure tests remain deterministic.
    pub fn overlay(
        &self,
        terminal_label: &str,
        format_clock: Option<&dyn Fn(u64) -> String>,
    ) -> Option<PanelConnOverlay> {
        match self {
            Self::Live { .. } => None,
            Self::Reconnecting { reason, host } => {
                let heading = match (reason, host.as_deref().filter(|h| !h.is_empty())) {
                    (ReconnectReason::HostOffline, Some(h)) => {
                        format!("Reconnecting to {h} · host offline")
                    }
                    (ReconnectReason::HostOffline, None) => "Reconnecting · host offline".into(),
                    (ReconnectReason::TermdRestart, Some(h)) => {
                        format!("Reconnecting to {h} · termd restarting")
                    }
                    (ReconnectReason::TermdRestart, None) => "termd restarting".into(),
                    (ReconnectReason::Waking, Some(h)) => format!("Reconnecting to {h} · waking"),
                    (ReconnectReason::Waking, None) => "Reconnecting · waking".into(),
                    (ReconnectReason::NetworkChanged, Some(h)) => {
                        format!("Reconnecting to {h} · network changed")
                    }
                    (ReconnectReason::NetworkChanged, None) => {
                        "Reconnecting · network changed".into()
                    }
                    (ReconnectReason::BusDropped, Some(h)) => {
                        format!("Reconnecting to {h} · bus down")
                    }
                    (ReconnectReason::BusDropped, None) => "Reconnecting · bus down".into(),
                };
                let detail = match reason {
                    ReconnectReason::TermdRestart => "Shells are alive; waiting for engine".into(),
                    ReconnectReason::HostOffline => "Waiting for host to come back online".into(),
                    ReconnectReason::Waking => "Checking link after wake".into(),
                    ReconnectReason::NetworkChanged => "Checking link after network change".into(),
                    ReconnectReason::BusDropped => "Waiting for bus connection".into(),
                };
                Some(PanelConnOverlay {
                    tone: PanelOverlayTone::Amber,
                    heading,
                    detail,
                    action: Some(PanelOverlayAction::Retry),
                })
            }
            Self::Lost {
                reason,
                host,
                detail,
            } => {
                let prefix = host
                    .as_deref()
                    .filter(|h| !h.is_empty())
                    .map(|h| format!("{h} · "))
                    .unwrap_or_default();
                let heading = match reason {
                    LostReason::BrainFailed => format!("{prefix}termd brain failed"),
                    LostReason::HolderLost => format!("{prefix}termd stopped"),
                    LostReason::NamespaceReset => format!("{prefix}namespace restarted"),
                    LostReason::HostUnreachable => format!("{prefix}host unreachable"),
                    LostReason::BridgeFailed => format!("{prefix}bridge failed"),
                    LostReason::Refused => format!("{prefix}connection refused"),
                    LostReason::Failed => format!("{prefix}connection lost"),
                };
                let detail = if !detail.trim().is_empty() {
                    detail.trim().to_owned()
                } else {
                    match reason {
                        LostReason::BrainFailed => {
                            "Shells are alive, frozen · run g3d upgrade --rescue".into()
                        }
                        LostReason::NamespaceReset => "Previous terminals are gone".into(),
                        _ => "Link could not recover automatically".into(),
                    }
                };
                let action = match reason {
                    LostReason::NamespaceReset => Some(PanelOverlayAction::Dismiss),
                    _ => Some(PanelOverlayAction::Retry),
                };
                Some(PanelConnOverlay {
                    tone: PanelOverlayTone::Red,
                    heading,
                    detail,
                    action,
                })
            }
            Self::Ended {
                exit,
                ended_at_ms,
                ended_at_approx,
                dismissible,
            } => {
                let mut parts = Vec::new();
                if let Some(ms) = ended_at_ms {
                    let clock = match format_clock {
                        Some(f) => f(*ms),
                        None => format_utc_hhmm(*ms),
                    };
                    if *ended_at_approx {
                        parts.push(format!("ended before {clock}"));
                    } else {
                        parts.push(format!("ended {clock}"));
                    }
                } else {
                    parts.push("ended".into());
                }
                if let Some(exit_text) = exit.as_ref().and_then(PanelExitInfo::summary) {
                    parts.push(exit_text);
                }
                let heading = if terminal_label.is_empty() {
                    "[exited]".into()
                } else {
                    format!("[exited] {terminal_label}")
                };
                Some(PanelConnOverlay {
                    tone: PanelOverlayTone::Muted,
                    heading,
                    detail: parts.join(" · "),
                    action: dismissible.then_some(PanelOverlayAction::Dismiss),
                })
            }
        }
    }
}

/// Formats a Unix epoch millisecond timestamp as UTC `HH:MM`.
pub fn format_utc_hhmm(epoch_ms: u64) -> String {
    let secs = epoch_ms / 1_000;
    let hh = (secs / 3_600) % 24;
    let mm = (secs / 60) % 60;
    format!("{hh:02}:{mm:02}")
}

/// Reports whether `seg` is a valid `g3d-termd` namespace or terminal id segment
/// (`[A-Za-z0-9._-]{1,64}`, excluding `.` and `..`, matching the bus mux protocol v1).
pub fn is_valid_termd_segment(seg: &str) -> bool {
    !seg.is_empty()
        && seg != "."
        && seg != ".."
        && seg.len() <= 64
        && seg
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-'))
}

/// Reports whether `host` is a valid host segment in `<host>/<ns>/<terminal>`.
pub fn is_valid_host_segment(host: &str) -> bool {
    let mut bytes = host.bytes();
    let Some(first) = bytes.next() else {
        return false;
    };
    host.len() <= 64
        && first.is_ascii_alphanumeric()
        && bytes.all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-'))
}

/// Parses a canonical bus-addressed remote terminal id `<host>/<ns>/<terminal>`.
pub fn parse_remote_terminal_id(id: &str) -> Option<(&str, &str, &str)> {
    let (host, rest) = id.split_once('/')?;
    let (ns, terminal) = rest.split_once('/')?;
    if terminal.contains('/') {
        return None;
    }
    (is_valid_host_segment(host) && is_valid_termd_segment(ns) && is_valid_termd_segment(terminal))
        .then_some((host, ns, terminal))
}

/// Reports whether `name` is a valid rmuxai agent name (`^[A-Za-z0-9][A-Za-z0-9_-]*$`,
/// `1..=58` bytes so `agent-<name>` fits in `g3d-termd`'s 64-byte terminal id limit,
/// matching `rmuxai`'s `parse_mux_id` and `wall_core::bus::is_bus_target`).
pub fn is_valid_remote_agent_name(name: &str) -> bool {
    let mut bytes = name.bytes();
    let Some(first) = bytes.next() else {
        return false;
    };
    name.len() <= 58
        && first.is_ascii_alphanumeric()
        && bytes.all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-'))
}

/// Reports whether `host` is a valid rmuxai bus host name (`^[A-Za-z0-9][A-Za-z0-9_-]*$`,
/// `1..=64` bytes, matching `rmuxai`'s `agent_bus::validate_host` and
/// `wall_core::bus::is_bus_target`).
pub fn is_valid_bus_host(host: &str) -> bool {
    let mut bytes = host.bytes();
    let Some(first) = bytes.next() else {
        return false;
    };
    host.len() <= 64
        && first.is_ascii_alphanumeric()
        && bytes.all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-'))
}

/// Parses a remote agent shorthand id `<name>@<host>` accepted by `agent bus run`'s mux socket.
pub fn parse_remote_agent_id(id: &str) -> Option<(&str, &str)> {
    let (name, host) = id.split_once('@')?;
    (is_valid_remote_agent_name(name) && is_valid_bus_host(host)).then_some((name, host))
}

/// Parsed remote mux identifier: either canonical `<host>/<ns>/<terminal>` or agent shorthand
/// `<name>@<host>`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RemoteId<'a> {
    Terminal {
        host: &'a str,
        ns: &'a str,
        terminal: &'a str,
    },
    Agent {
        name: &'a str,
        host: &'a str,
    },
}

impl<'a> RemoteId<'a> {
    /// Remote host segment named by this identifier.
    pub fn host(&self) -> &'a str {
        match *self {
            Self::Terminal { host, .. } | Self::Agent { host, .. } => host,
        }
    }
}

/// Parses either a canonical `<host>/<ns>/<terminal>` remote terminal id or an agent shorthand
/// `<name>@<host>`.
pub fn parse_remote_id(id: &str) -> Option<RemoteId<'_>> {
    if let Some((host, ns, terminal)) = parse_remote_terminal_id(id) {
        return Some(RemoteId::Terminal { host, ns, terminal });
    }
    if let Some((name, host)) = parse_remote_agent_id(id) {
        return Some(RemoteId::Agent { name, host });
    }
    None
}

/// Reports whether `id` is a valid remote mux id (`<host>/<ns>/<terminal>` or `<name>@<host>`).
pub fn is_remote_id(id: &str) -> bool {
    parse_remote_id(id).is_some()
}

/// Extracts the remote host segment from `<host>/<ns>/<terminal>` or `<name>@<host>`.
pub fn remote_id_host(id: &str) -> Option<&str> {
    parse_remote_id(id).map(|r| r.host())
}

/// Reports whether `id` is a canonical `<host>/<ns>/<terminal>` remote terminal id.
pub fn is_remote_terminal_id(id: &str) -> bool {
    parse_remote_terminal_id(id).is_some()
}

/// Builds a validated `<host>/<ns>/<terminal>` remote terminal id.
pub fn remote_terminal_id(host: &str, ns: &str, terminal: &str) -> Option<String> {
    (is_valid_host_segment(host) && is_valid_termd_segment(ns) && is_valid_termd_segment(terminal))
        .then(|| format!("{host}/{ns}/{terminal}"))
}

/// Builds the canonical `<host>/agents/agent-<name>` remote terminal id for an rmuxai agent,
/// layering agent session naming on top of [`remote_terminal_id`].
pub fn remote_agent_terminal_id(host: &str, agent_name: &str) -> Option<String> {
    if agent_name.is_empty() {
        return None;
    }
    let terminal = format!("agent-{agent_name}");
    remote_terminal_id(host, "agents", &terminal)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn wire_reasons_map_all_known_values_and_fall_back_on_unknown() {
        assert_eq!(
            ReconnectReason::from_wire(Some("termd_restart")),
            ReconnectReason::TermdRestart
        );
        assert_eq!(
            ReconnectReason::from_wire(Some("host_offline")),
            ReconnectReason::HostOffline
        );
        assert_eq!(
            ReconnectReason::from_wire(Some("bus_down")),
            ReconnectReason::BusDropped
        );
        assert_eq!(
            ReconnectReason::from_wire(Some("waking")),
            ReconnectReason::Waking
        );
        assert_eq!(
            ReconnectReason::from_wire(Some("network_changed")),
            ReconnectReason::NetworkChanged
        );
        assert_eq!(
            ReconnectReason::from_wire(Some("future_reason")),
            ReconnectReason::BusDropped
        );
        assert_eq!(
            ReconnectReason::from_wire(None),
            ReconnectReason::BusDropped
        );

        assert_eq!(
            LostReason::from_wire(Some("brain_failed")),
            LostReason::BrainFailed
        );
        assert_eq!(
            LostReason::from_wire(Some("holder_lost")),
            LostReason::HolderLost
        );
        assert_eq!(
            LostReason::from_wire(Some("namespace_reset")),
            LostReason::NamespaceReset
        );
        assert_eq!(
            LostReason::from_wire(Some("host_unreachable")),
            LostReason::HostUnreachable
        );
        assert_eq!(
            LostReason::from_wire(Some("bridge_failed")),
            LostReason::BridgeFailed
        );
        assert_eq!(LostReason::from_wire(Some("refused")), LostReason::Refused);
        assert_eq!(LostReason::from_wire(Some("failed")), LostReason::Failed);
        assert_eq!(
            LostReason::from_wire(Some("future_lost_reason")),
            LostReason::Failed
        );
    }

    #[test]
    fn panel_conn_state_roundtrips_json_and_predicates() {
        let cases = [
            PanelConnState::Live {
                instance: "inst-1".into(),
                generation: 2,
            },
            PanelConnState::Reconnecting {
                reason: ReconnectReason::HostOffline,
                host: Some("peer-a".into()),
            },
            PanelConnState::Lost {
                reason: LostReason::BrainFailed,
                host: Some("peer-a".into()),
                detail: "engine stopped".into(),
            },
            PanelConnState::Ended {
                exit: Some(PanelExitInfo {
                    code: Some(0),
                    signal: None,
                }),
                ended_at_ms: Some(1_796_662_800_000),
                ended_at_approx: false,
                dismissible: true,
            },
        ];

        assert!(cases[0].is_live());
        assert!(!cases[1].is_live());
        assert_eq!(cases[1].host(), Some("peer-a"));
        assert!(!cases[2].is_ended());
        assert!(cases[3].is_ended());
        assert!(cases[3].is_dismissible_ended());

        for state in cases {
            let encoded = serde_json::to_string(&state).unwrap();
            let decoded: PanelConnState = serde_json::from_str(&encoded).unwrap();
            assert_eq!(decoded, state);
        }

        // `BusDropped` serializes as `"bus_down"` (matching `as_str()`) and still accepts `"bus_dropped"`.
        let bus_down = serde_json::to_string(&ReconnectReason::BusDropped).unwrap();
        assert_eq!(bus_down, r#""bus_down""#);
        assert_eq!(
            serde_json::from_str::<ReconnectReason>(r#""bus_down""#).unwrap(),
            ReconnectReason::BusDropped
        );
        assert_eq!(
            serde_json::from_str::<ReconnectReason>(r#""bus_dropped""#).unwrap(),
            ReconnectReason::BusDropped
        );
    }

    #[test]
    fn title_pills_and_overlay_copy_cover_all_non_live_states() {
        let live = PanelConnState::default();
        assert_eq!(live.title_pill(), None);
        assert_eq!(live.overlay("shell-1", None), None);
        assert!(!live.can_dismiss());

        let offline = PanelConnState::Reconnecting {
            reason: ReconnectReason::HostOffline,
            host: Some("peer-a".into()),
        };
        assert_eq!(offline.title_pill(), Some("offline"));
        assert!(offline.can_dismiss());
        let local_restart = PanelConnState::Reconnecting {
            reason: ReconnectReason::TermdRestart,
            host: None,
        };
        assert!(!local_restart.can_dismiss());
        let ov = offline.overlay("shell-1", None).unwrap();
        assert_eq!(ov.tone, PanelOverlayTone::Amber);
        assert!(ov.heading.contains("peer-a"));
        assert_eq!(ov.action, Some(PanelOverlayAction::Retry));

        let brain = PanelConnState::Lost {
            reason: LostReason::BrainFailed,
            host: Some("peer-a".into()),
            detail: String::new(),
        };
        assert_eq!(brain.title_pill(), Some("brain failed"));
        assert!(brain.can_dismiss());
        let ov = brain.overlay("shell-1", None).unwrap();
        assert_eq!(ov.tone, PanelOverlayTone::Red);
        assert!(ov.detail.contains("g3d upgrade --rescue"));
        assert_eq!(ov.action, Some(PanelOverlayAction::Retry));

        // 10:42:00 UTC on epoch day 0 = 38520s * 1000
        let exact = PanelConnState::Ended {
            exit: Some(PanelExitInfo {
                code: Some(0),
                signal: None,
            }),
            ended_at_ms: Some((10 * 3600 + 42 * 60) * 1000),
            ended_at_approx: false,
            dismissible: true,
        };
        assert_eq!(exact.title_pill(), Some("exited"));
        assert!(exact.can_dismiss());
        let ov = exact.overlay("peer-a/rs-wall/t1", None).unwrap();
        assert_eq!(ov.tone, PanelOverlayTone::Muted);
        assert_eq!(ov.heading, "[exited] peer-a/rs-wall/t1");
        assert_eq!(ov.detail, "ended 10:42 · code 0");
        assert_eq!(ov.action, Some(PanelOverlayAction::Dismiss));

        let approx = PanelConnState::Ended {
            exit: Some(PanelExitInfo {
                code: None,
                signal: Some("SIGTERM".into()),
            }),
            ended_at_ms: Some((11 * 3600 + 5 * 60) * 1000),
            ended_at_approx: true,
            dismissible: true,
        };
        let ov = approx.overlay("peer-a/rs-wall/t2", None).unwrap();
        assert_eq!(ov.detail, "ended before 11:05 · SIGTERM");
    }

    #[test]
    fn remote_terminal_id_parses_generic_shells_and_agents_and_rejects_bad_inputs() {
        assert_eq!(
            parse_remote_terminal_id("peer-a/rs-wall/t1"),
            Some(("peer-a", "rs-wall", "t1"))
        );
        assert_eq!(
            parse_remote_terminal_id("box.1/agents/agent-lead_2"),
            Some(("box.1", "agents", "agent-lead_2"))
        );
        assert!(is_remote_terminal_id("peer-a/default/shell-1"));
        assert_eq!(
            remote_terminal_id("peer-a", "rs-wall", "t1").as_deref(),
            Some("peer-a/rs-wall/t1")
        );
        assert_eq!(
            remote_agent_terminal_id("peer-a", "lead").as_deref(),
            Some("peer-a/agents/agent-lead")
        );

        for bad in [
            "",
            "t1",
            "agents/t1",
            "peer-a/rs-wall/t1/extra",
            "peer-a/./t1",
            "peer-a/../t1",
            "peer-a/rs-wall/.",
            "peer-a/rs-wall/..",
            "-badhost/rs-wall/t1",
            "peer-a//t1",
            "peer-a/rs-wall/",
            "peer-a/rs-wall/bad space",
            "peer-a/rs-wall/bad;cmd",
        ] {
            assert_eq!(
                parse_remote_terminal_id(bad),
                None,
                "expected invalid remote id: {bad:?}"
            );
        }
        assert_eq!(remote_agent_terminal_id("peer-a", ""), None);
    }

    #[test]
    fn remote_agent_shorthand_id_parses_valid_and_rejects_bad_inputs() {
        assert_eq!(
            parse_remote_agent_id("coder@peer-a"),
            Some(("coder", "peer-a"))
        );
        assert_eq!(
            parse_remote_agent_id("lead_2-dev@box_1"),
            Some(("lead_2-dev", "box_1"))
        );
        // Exact upper-length boundaries: 58-byte agent name (`agent-<name>` == 64 bytes) and
        // 64-byte bus host are accepted; 59-byte agent name and 65-byte host are rejected.
        let max_name = "a".repeat(58);
        let over_name = "a".repeat(59);
        let max_host = "h".repeat(64);
        let over_host = "h".repeat(65);
        let max_valid = format!("{max_name}@{max_host}");
        assert_eq!(
            parse_remote_agent_id(&max_valid),
            Some((max_name.as_str(), max_host.as_str()))
        );
        assert_eq!(parse_remote_agent_id(&format!("{over_name}@peer-a")), None);
        assert_eq!(parse_remote_agent_id(&format!("coder@{over_host}")), None);

        assert_eq!(
            parse_remote_id("coder@peer-a"),
            Some(RemoteId::Agent {
                name: "coder",
                host: "peer-a",
            })
        );
        assert_eq!(
            parse_remote_id("peer-a/rs-wall/t1"),
            Some(RemoteId::Terminal {
                host: "peer-a",
                ns: "rs-wall",
                terminal: "t1",
            })
        );
        assert!(is_remote_id("coder@peer-a"));
        assert!(is_remote_id("peer-a/rs-wall/t1"));
        assert!(!is_remote_terminal_id("coder@peer-a"));
        assert_eq!(remote_id_host("coder@peer-a"), Some("peer-a"));
        assert_eq!(remote_id_host("peer-a/rs-wall/t1"), Some("peer-a"));

        for bad in [
            "",
            "@peer-a",
            "coder@",
            "coder@@peer-a",
            "a@b@c",
            "--clear@peer-a",
            "-x@peer-a",
            "_foo@peer-a",
            ".foo@peer-a",
            "lead.dev@peer-a",
            "coder@box.1",
            ".@peer-a",
            "..@peer-a",
            "coder@-badhost",
            "coder@_badhost",
            "coder@peer-a/extra",
            "ns/coder@peer-a",
            "coder@peer a",
            "coder;x@peer-a",
            "plain-term",
        ] {
            assert_eq!(
                parse_remote_agent_id(bad),
                None,
                "expected invalid remote agent id: {bad:?}"
            );
            assert!(!is_remote_id(bad), "expected !is_remote_id: {bad:?}");
        }
    }

    #[test]
    fn owner_badge_and_resize_confirm_format_device_and_shared_copy() {
        let phone = PanelOwnerInfo {
            conn: 4,
            client: "rmuxai-input/handset".into(),
            transient: true,
        };
        assert_eq!(phone.display_label(), "handset");

        let badge = PanelOwnerBadge::for_panel(true, PanelRole::Attach, 48, 28, Some(&phone))
            .expect("attach badge");
        assert_eq!(badge.text, "48×28 · handset");
        assert_eq!(badge.owner_label.as_deref(), Some("handset"));
        assert!(badge.owner_transient);
        assert!(badge.can_take);
        assert!(!badge.read_only);

        let vacant =
            PanelOwnerBadge::for_panel(true, PanelRole::Attach, 127, 40, None).expect("shared");
        assert_eq!(vacant.text, "127×40 · shared");
        assert_eq!(vacant.owner_label, None);
        assert!(!vacant.owner_transient);
        assert!(vacant.can_take);
        assert!(!vacant.read_only);

        let watch = PanelOwnerBadge::for_panel(true, PanelRole::Watch, 127, 40, Some(&phone))
            .expect("watch badge");
        assert_eq!(watch.text, "127×40 · handset · read-only");
        assert!(!watch.can_take);
        assert!(watch.read_only);

        let watch_vacant =
            PanelOwnerBadge::for_panel(true, PanelRole::Watch, 80, 24, None).expect("watch vacant");
        assert_eq!(watch_vacant.text, "80×24 · read-only");
        assert!(!watch_vacant.can_take);
        assert!(watch_vacant.read_only);

        assert_eq!(
            PanelOwnerBadge::for_panel(true, PanelRole::Own, 127, 40, Some(&phone)),
            None
        );
        assert_eq!(
            PanelOwnerBadge::for_panel(false, PanelRole::Attach, 48, 28, Some(&phone)),
            None
        );

        let confirm = ResizeTakeConfirm::new("peer-a/rs-wall/t1", 120, 36, phone);
        assert_eq!(confirm.prompt, "Owned by handset · Take & resize?");

        let anon = PanelOwnerInfo {
            conn: 9,
            client: String::new(),
            transient: false,
        };
        assert_eq!(
            ResizeTakeConfirm::format_prompt(&anon),
            "Owned by another viewer · Take & resize?"
        );
    }
}
