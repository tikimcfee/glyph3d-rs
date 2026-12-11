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
