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
    /// The daemon is restarting; cells are cleared and the same connection comes back by itself.
    Reconnecting,
    /// The connection ended, `detail` says why. This session does not come back: whoever wants
    /// the terminal attaches again once its group is live.
    Lost {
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
    pub const fn is_ended(&self) -> bool {
        matches!(self, Self::Ended { .. })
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

/// Builds a validated `<host>/<ns>/<terminal>` remote terminal id.
#[must_use]
pub fn remote_terminal_id(host: &str, ns: &str, terminal: &str) -> Option<String> {
    (is_valid_host_segment(host) && is_valid_termd_segment(ns) && is_valid_termd_segment(terminal))
        .then(|| format!("{host}/{ns}/{terminal}"))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Reports whether `role` owns the terminal's PTY size (`Role::Own`).
    pub(crate) const fn role_is_owner(role: Role) -> bool {
        matches!(role, Role::Own)
    }

    /// Short human-facing device/client label from `g3d-termd` `OwnerInfo.client` / `WriterInfo.client`,
    /// stripping legacy rmuxai transport prefixes (`rmuxai-input/`, `rmuxai-screen/`, `rmuxai-attach/`,
    /// `rmuxai-auto/`) when a non-empty device name follows.
    pub(crate) fn client_display_label(client: &str) -> &str {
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

    /// Reports whether `id` is a canonical `<host>/<ns>/<terminal>` remote terminal id.
    pub(crate) fn is_remote_terminal_id(id: &str) -> bool {
        parse_remote_terminal_id(id).is_some()
    }

    /// Builds the canonical `<host>/agents/agent-<name>` remote terminal id for an rmuxai agent,
    /// layering agent session naming on top of [`remote_terminal_id`].
    pub(crate) fn remote_agent_terminal_id(host: &str, agent_name: &str) -> Option<String> {
        if agent_name.is_empty() {
            return None;
        }
        let terminal = format!("agent-{agent_name}");
        remote_terminal_id(host, "agents", &terminal)
    }

    #[test]
    fn remote_id_helpers_round_trip() {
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
