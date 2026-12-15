//! App-agnostic terminal connection lifecycle state ([`PanelConnState`]) and canonical
//! remote terminal identifier helpers (`<host>/<ns>/<terminal>`), shared across
//! `term-session`, Stage (`glyph-host`), and any terminal frontend.
//!
//! Leaving [`PanelConnState::Live`] clears stale cells completely (no ghost of old text);
//! returning to `Live` swaps in an authoritative `REPAINT` atomically.

use serde::{Deserialize, Serialize};

/// Active PTY owner metadata (`g3d-wire` canonical type).
pub use termd_client::OwnerInfo;
/// Subscription ownership role (`g3d-wire` canonical type: `Watch | Attach | Own`).
pub use termd_client::Role;
/// Most recent interactive writer metadata (`g3d-wire` canonical type).
pub use termd_client::WriterInfo;

/// Reports whether `role` owns the terminal's PTY size (`Role::Own`).
#[must_use]
pub const fn role_is_owner(role: Role) -> bool {
    matches!(role, Role::Own)
}

/// Short human-facing device/client label from `g3d-termd` `OwnerInfo.client` / `WriterInfo.client`,
/// stripping legacy rmuxai transport prefixes (`rmuxai-input/`, `rmuxai-screen/`, `rmuxai-attach/`,
/// `rmuxai-auto/`) when a non-empty device name follows.
#[must_use]
pub fn client_display_label(client: &str) -> &str {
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

/// Why a terminal session's transport is currently reconnecting.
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
    /// Parses the wire `reason` string from `stream.sock` `watch_links` or reconnect notices.
    /// Unknown reasons map to [`Self::BusDropped`] for forward compatibility.
    #[must_use]
    pub fn from_wire(reason: Option<&str>) -> Self {
        match reason {
            Some("termd_restart") => Self::TermdRestart,
            Some("host_offline" | "not_ready") => Self::HostOffline,
            Some("bus_down" | "bus_dropped") => Self::BusDropped,
            Some("waking" | "wake") => Self::Waking,
            Some("network_changed" | "network") => Self::NetworkChanged,
            _ => Self::BusDropped,
        }
    }

    #[must_use]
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

/// Why a terminal session's transport cannot recover automatically without operator or daemon
/// intervention.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum LostReason {
    BrainFailed,
    HolderLost,
    NamespaceReset,
    HostUnreachable,
    BridgeFailed,
    BusStreamUnavailable,
    Timeout,
    Refused,
    Failed,
}

impl LostReason {
    /// Parses a wire `reason` string for a non-auto-recovering session loss.
    /// Unknown reasons map to [`Self::Failed`] for forward compatibility.
    #[must_use]
    pub fn from_wire(reason: Option<&str>) -> Self {
        match reason {
            Some("brain_failed") => Self::BrainFailed,
            Some("holder_lost") => Self::HolderLost,
            Some("namespace_reset") => Self::NamespaceReset,
            Some("host_unreachable" | "unavailable") => Self::HostUnreachable,
            Some("bridge_failed") => Self::BridgeFailed,
            Some("bus_stream_unavailable" | "stream_unavailable") => Self::BusStreamUnavailable,
            Some("timeout") => Self::Timeout,
            Some("refused") => Self::Refused,
            _ => Self::Failed,
        }
    }

    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::BrainFailed => "brain_failed",
            Self::HolderLost => "holder_lost",
            Self::NamespaceReset => "namespace_reset",
            Self::HostUnreachable => "host_unreachable",
            Self::BridgeFailed => "bridge_failed",
            Self::BusStreamUnavailable => "bus_stream_unavailable",
            Self::Timeout => "timeout",
            Self::Refused => "refused",
            Self::Failed => "failed",
        }
    }
}

/// Process exit status attached to a [`PanelConnState::Ended`] terminal.
#[derive(Clone, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct PanelExitInfo {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub code: Option<i32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub signal: Option<String>,
}

impl PanelExitInfo {
    /// Compact exit summary (`"code 0"` or `"SIGTERM"`), or `None` when unknown.
    #[must_use]
    pub fn summary(&self) -> Option<String> {
        if let Some(sig) = self.signal.as_deref().filter(|s| !s.is_empty()) {
            Some(sig.to_owned())
        } else {
            self.code.map(|c| format!("code {c}"))
        }
    }
}

/// Connection lifecycle state of a mounted terminal session.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "state", rename_all = "snake_case")]
pub enum PanelConnState {
    /// Connected to a serving daemon/bridge and synced via `REPAINT`/`OUTPUT`/`CELLS`.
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

impl PanelConnState {
    #[must_use]
    pub const fn is_live(&self) -> bool {
        matches!(self, Self::Live { .. })
    }

    /// Daemon brain generation when [`Self::Live`] and known (`> 0`), else `None`.
    #[must_use]
    pub const fn generation(&self) -> Option<u64> {
        match self {
            Self::Live { generation, .. } if *generation > 0 => Some(*generation),
            _ => None,
        }
    }

    #[must_use]
    pub const fn is_reconnecting(&self) -> bool {
        matches!(self, Self::Reconnecting { .. })
    }

    #[must_use]
    pub const fn is_lost(&self) -> bool {
        matches!(self, Self::Lost { .. })
    }

    #[must_use]
    pub const fn is_ended(&self) -> bool {
        matches!(self, Self::Ended { .. })
    }

    #[must_use]
    pub const fn is_dismissible_ended(&self) -> bool {
        matches!(
            self,
            Self::Ended {
                dismissible: true,
                ..
            }
        )
    }

    /// Host name attached to a remote `Reconnecting`/`Lost` state, if any.
    #[must_use]
    pub fn host(&self) -> Option<&str> {
        match self {
            Self::Reconnecting { host, .. } | Self::Lost { host, .. } => host.as_deref(),
            Self::Live { .. } | Self::Ended { .. } => None,
        }
    }
}

/// Reports whether `seg` is a valid `g3d-termd` namespace or terminal id segment
/// (`[A-Za-z0-9._-]{1,64}`, excluding `.` and `..`, matching the bus mux protocol v1).
#[must_use]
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
#[must_use]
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
#[must_use]
pub fn parse_remote_terminal_id(id: &str) -> Option<(&str, &str, &str)> {
    let (host, rest) = id.split_once('/')?;
    let (ns, terminal) = rest.split_once('/')?;
    if terminal.contains('/') {
        return None;
    }
    (is_valid_host_segment(host) && is_valid_termd_segment(ns) && is_valid_termd_segment(terminal))
        .then_some((host, ns, terminal))
}

/// Reports whether `id` is a canonical `<host>/<ns>/<terminal>` remote terminal id.
#[must_use]
pub fn is_remote_terminal_id(id: &str) -> bool {
    parse_remote_terminal_id(id).is_some()
}

/// Extracts the remote host segment from a canonical `<host>/<ns>/<terminal>` id.
#[must_use]
pub fn remote_terminal_host(id: &str) -> Option<&str> {
    parse_remote_terminal_id(id).map(|(host, _, _)| host)
}

/// Builds a validated `<host>/<ns>/<terminal>` remote terminal id.
#[must_use]
pub fn remote_terminal_id(host: &str, ns: &str, terminal: &str) -> Option<String> {
    (is_valid_host_segment(host) && is_valid_termd_segment(ns) && is_valid_termd_segment(terminal))
        .then(|| format!("{host}/{ns}/{terminal}"))
}

/// Builds the canonical `<host>/agents/agent-<name>` remote terminal id for an rmuxai agent,
/// layering agent session naming on top of [`remote_terminal_id`].
#[must_use]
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
    fn wire_reasons_and_remote_id_helpers_round_trip() {
        assert_eq!(
            ReconnectReason::from_wire(Some("termd_restart")),
            ReconnectReason::TermdRestart
        );
        assert_eq!(
            ReconnectReason::from_wire(Some("not_ready")),
            ReconnectReason::HostOffline
        );
        assert_eq!(
            ReconnectReason::from_wire(Some("unknown_future")),
            ReconnectReason::BusDropped
        );
        assert_eq!(
            LostReason::from_wire(Some("brain_failed")),
            LostReason::BrainFailed
        );
        assert_eq!(
            LostReason::from_wire(Some("stream_unavailable")),
            LostReason::BusStreamUnavailable
        );
        assert_eq!(LostReason::from_wire(None), LostReason::Failed);

        assert_eq!(
            parse_remote_terminal_id("hub/agents/agent-foo"),
            Some(("hub", "agents", "agent-foo"))
        );
        assert!(is_remote_terminal_id("hub/default/t1"));
        assert!(!is_remote_terminal_id("hub/../t1"));
        assert!(!is_remote_terminal_id("hub/ns/a/b"));
        assert_eq!(
            remote_agent_terminal_id("hub", "lead").as_deref(),
            Some("hub/agents/agent-lead")
        );
        assert_eq!(client_display_label("rmuxai-attach/phone"), "phone");
        assert!(role_is_owner(Role::Own));
        assert!(!role_is_owner(Role::Attach));
    }
}
