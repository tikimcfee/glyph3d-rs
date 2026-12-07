//! Per-panel connection state ([`PanelConnState`]) shared between `term-session`,
//! `wall-core`, and every renderer (wgpu and Makepad).
//!
//! Leaving [`PanelConnState::Live`] clears stale cells completely (no ghost of old text);
//! returning to `Live` swaps in an authoritative `REPAINT` atomically.

use serde::{Deserialize, Serialize};

/// Why a panel's transport is currently reconnecting.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ReconnectReason {
    TermdRestart,
    HostOffline,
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

impl PanelConnState {
    pub const fn is_live(&self) -> bool {
        matches!(self, Self::Live { .. })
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

    pub fn host(&self) -> Option<&str> {
        match self {
            Self::Reconnecting { host, .. } | Self::Lost { host, .. } => host.as_deref(),
            Self::Live { .. } | Self::Ended { .. } => None,
        }
    }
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
    }
}
