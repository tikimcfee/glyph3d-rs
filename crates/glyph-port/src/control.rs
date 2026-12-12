//! Newline-delimited JSON ControlPort protocol for CLI verbs, state queries, and event streams.

use glyph_wm::{CameraProjection, OutputId, WindowId, WmAction, WorkspaceId};
use serde::{Deserialize, Serialize};

/// ControlPort protocol version.
pub const CONTROL_VERSION: u32 = 1;

/// Request sent by an external client (CLI, script, test harness) over the ControlPort socket.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ControlRequest {
    pub id: u64,
    pub command: ControlCommand,
}

/// Supported ControlPort commands.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum ControlCommand {
    Ping,
    Snapshot,
    Dispatch {
        action: WmAction,
    },
    SpawnTerminal {
        title: Option<String>,
        command: Option<Vec<String>>,
    },
    SpawnRepoScene {
        path: String,
        title: Option<String>,
    },
    ListPorts,
    SpawnApp {
        argv: Vec<String>,
        title: Option<String>,
    },
    SpawnRemoteTty {
        host: String,
        command: Option<Vec<String>>,
        title: Option<String>,
    },
    ConnectRemoteStream {
        addr: String,
        title: Option<String>,
    },
    /// Live runtime diagnostics & metrics (FPS/frame-time percentiles, RSS memory, GPU/provider counts).
    Inspect,
    /// Cached launcher applications and currently tracked child processes.
    ListApps,
    /// Terminate one tracked child process launched by this host (by exact PID).
    KillApp {
        pid: u32,
    },
    /// Force-refresh the write-through application launcher cache.
    RefreshAppCache,
    /// Query an optional host adapter by name (e.g. `"fleet"`), keeping `glyph-port` content-agnostic.
    QueryAdapter {
        name: String,
    },
    SubscribeEvents,
}

/// Reply returned by the compositor for one [`ControlRequest`].
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ControlResponse {
    pub id: u64,
    pub ok: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub result: Option<serde_json::Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

impl ControlResponse {
    #[must_use]
    pub fn ok(id: u64, result: serde_json::Value) -> Self {
        Self {
            id,
            ok: true,
            result: Some(result),
            error: None,
        }
    }

    #[must_use]
    pub fn err(id: u64, msg: impl Into<String>) -> Self {
        Self {
            id,
            ok: false,
            result: None,
            error: Some(msg.into()),
        }
    }
}

/// Event pushed to `SubscribeEvents` clients.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "event", rename_all = "snake_case")]
pub enum WmEvent {
    WindowOpened {
        window: WindowId,
        title: String,
    },
    WindowClosed {
        window: WindowId,
    },
    FocusChanged {
        window: Option<WindowId>,
    },
    WorkspaceChanged {
        output: OutputId,
        workspace: WorkspaceId,
    },
    ProjectionChanged {
        output: OutputId,
        projection: CameraProjection,
    },
    OverviewChanged {
        output: OutputId,
        overview: bool,
    },
}

/// Serialize any control message as a single JSON line (`\n`-terminated).
pub fn encode_line<T: Serialize>(value: &T) -> Result<String, serde_json::Error> {
    let mut line = serde_json::to_string(value)?;
    line.push('\n');
    Ok(line)
}

/// Parse one newline-terminated [`ControlRequest`].
pub fn decode_request(line: &str) -> Result<ControlRequest, serde_json::Error> {
    serde_json::from_str(line.trim())
}

/// Parse one newline-terminated [`ControlResponse`].
pub fn decode_response(line: &str) -> Result<ControlResponse, serde_json::Error> {
    serde_json::from_str(line.trim())
}

#[cfg(test)]
mod tests {
    use glyph_wm::{
        CameraProjection, Direction, KeyboardInteractivity, LayerAnchor, LayerZ, OutputId, Side,
        SurfaceId, WindowId, WmAction, WorkspaceId,
    };

    use super::*;

    #[test]
    fn control_version_is_v1() {
        assert_eq!(CONTROL_VERSION, 1);
    }

    #[test]
    fn control_requests_roundtrip_all_variants() {
        let cases = vec![
            ControlRequest {
                id: 1,
                command: ControlCommand::Ping,
            },
            ControlRequest {
                id: 2,
                command: ControlCommand::Snapshot,
            },
            ControlRequest {
                id: 3,
                command: ControlCommand::Dispatch {
                    action: WmAction::FocusDir(Direction::Right),
                },
            },
            ControlRequest {
                id: 4,
                command: ControlCommand::Dispatch {
                    action: WmAction::ConsumeOrExpel(Side::Left),
                },
            },
            ControlRequest {
                id: 5,
                command: ControlCommand::Dispatch {
                    action: WmAction::AddLayerSurface {
                        output: OutputId(1),
                        surface: SurfaceId(9),
                        layer: LayerZ::Top,
                        anchor: LayerAnchor::TOP_BAR,
                        size: (0.0, 28.0),
                        margin: [0.0; 4],
                        exclusive_zone: 28.0,
                        keyboard: KeyboardInteractivity::None,
                    },
                },
            },
            ControlRequest {
                id: 6,
                command: ControlCommand::SpawnTerminal {
                    title: Some("shell\nwith\nnewlines".to_owned()),
                    command: Some(vec![
                        "/bin/sh".to_owned(),
                        "-lc".to_owned(),
                        "ls".to_owned(),
                    ]),
                },
            },
            ControlRequest {
                id: 7,
                command: ControlCommand::SpawnTerminal {
                    title: None,
                    command: None,
                },
            },
            ControlRequest {
                id: 8,
                command: ControlCommand::SpawnRepoScene {
                    path: "/workspace/repo".to_owned(),
                    title: Some("Repo 3D".to_owned()),
                },
            },
            ControlRequest {
                id: 9,
                command: ControlCommand::ListPorts,
            },
            ControlRequest {
                id: 10,
                command: ControlCommand::SpawnApp {
                    argv: vec!["firefox".to_owned()],
                    title: None,
                },
            },
            ControlRequest {
                id: 11,
                command: ControlCommand::SpawnRemoteTty {
                    host: "remote-box".to_owned(),
                    command: None,
                    title: Some("ssh".to_owned()),
                },
            },
            ControlRequest {
                id: 12,
                command: ControlCommand::ConnectRemoteStream {
                    addr: "127.0.0.1:9900".to_owned(),
                    title: None,
                },
            },
            ControlRequest {
                id: 13,
                command: ControlCommand::Inspect,
            },
            ControlRequest {
                id: 14,
                command: ControlCommand::ListApps,
            },
            ControlRequest {
                id: 15,
                command: ControlCommand::KillApp { pid: 4242 },
            },
            ControlRequest {
                id: 16,
                command: ControlCommand::RefreshAppCache,
            },
            ControlRequest {
                id: 17,
                command: ControlCommand::QueryAdapter {
                    name: "fleet".to_owned(),
                },
            },
            ControlRequest {
                id: 18,
                command: ControlCommand::SubscribeEvents,
            },
        ];

        for req in cases {
            let line = encode_line(&req).expect("encode ControlRequest");
            assert!(line.ends_with('\n'), "encoded line must end with LF");
            assert_eq!(
                line.matches('\n').count(),
                1,
                "NDJSON line must contain exactly one trailing newline: {line:?}"
            );
            let decoded = decode_request(&line).expect("decode ControlRequest");
            assert_eq!(decoded, req);
        }
    }

    #[test]
    fn control_response_ok_and_err_omit_none_fields() {
        let ok = ControlResponse::ok(42, serde_json::json!({"pong": true, "version": 1}));
        let ok_line = encode_line(&ok).expect("encode ok response");
        assert!(ok_line.ends_with('\n'));
        assert!(
            !ok_line.contains("\"error\""),
            "ok response must omit error"
        );
        assert_eq!(decode_response(&ok_line).expect("decode ok"), ok);

        let err = ControlResponse::err(43, "unknown command");
        let err_line = encode_line(&err).expect("encode err response");
        assert!(err_line.ends_with('\n'));
        assert!(
            !err_line.contains("\"result\""),
            "err response must omit result"
        );
        assert_eq!(decode_response(&err_line).expect("decode err"), err);
    }

    #[test]
    fn wm_event_all_variants_roundtrip_and_wire_tags() {
        let events = vec![
            (
                "window_opened",
                WmEvent::WindowOpened {
                    window: WindowId(7),
                    title: "term-1".to_owned(),
                },
            ),
            (
                "window_closed",
                WmEvent::WindowClosed {
                    window: WindowId(7),
                },
            ),
            (
                "focus_changed",
                WmEvent::FocusChanged {
                    window: Some(WindowId(8)),
                },
            ),
            ("focus_changed", WmEvent::FocusChanged { window: None }),
            (
                "workspace_changed",
                WmEvent::WorkspaceChanged {
                    output: OutputId(1),
                    workspace: WorkspaceId(2),
                },
            ),
            (
                "projection_changed",
                WmEvent::ProjectionChanged {
                    output: OutputId(1),
                    projection: CameraProjection::Perspective,
                },
            ),
            (
                "overview_changed",
                WmEvent::OverviewChanged {
                    output: OutputId(1),
                    overview: true,
                },
            ),
        ];

        for (tag, ev) in events {
            let line = encode_line(&ev).expect("encode WmEvent");
            assert!(line.ends_with('\n'));
            assert!(
                line.contains(&format!("\"event\":\"{tag}\"")),
                "expected event tag {tag} in {line}"
            );
            let parsed: WmEvent = serde_json::from_str(line.trim()).expect("decode WmEvent");
            assert_eq!(parsed, ev);
        }
    }

    #[test]
    fn decode_trims_crlf_and_rejects_malformed_or_empty_lines() {
        let req = ControlRequest {
            id: 99,
            command: ControlCommand::Ping,
        };
        let mut wire = encode_line(&req).expect("encode");
        wire.pop();
        wire.push_str("\r\n");
        let padded = format!("   {wire}   ");
        assert_eq!(decode_request(&padded).expect("decode CRLF"), req);

        assert!(decode_request("").is_err());
        assert!(decode_request("   \r\n").is_err());
        assert!(decode_request("{not valid json}").is_err());
        assert!(decode_request("{\"id\":1,\"command\":{\"type\":\"nope\"}}").is_err());

        assert!(decode_response("").is_err());
        assert!(decode_response("{\"id\":1}").is_err());
    }

    #[test]
    fn multi_line_ndjson_stream_framing() {
        let r1 = ControlRequest {
            id: 1,
            command: ControlCommand::Ping,
        };
        let r2 = ControlRequest {
            id: 2,
            command: ControlCommand::Snapshot,
        };
        let stream = format!(
            "{}{}",
            encode_line(&r1).expect("r1"),
            encode_line(&r2).expect("r2")
        );
        let decoded: Vec<ControlRequest> = stream
            .lines()
            .map(|l| decode_request(l).expect("decode stream line"))
            .collect();
        assert_eq!(decoded, vec![r1, r2]);
    }
}
