//! Newline-delimited JSON ControlPort protocol for CLI verbs, state queries, and event streams.

use glyph_wm::{CameraProjection, OutputId, WindowId, WmAction, WorkspaceId};
use serde::{Deserialize, Serialize};

/// ControlPort protocol version.
pub const CONTROL_VERSION: u32 = 1;

/// Maximum inbound ControlPort NDJSON request line length (`1 MiB`, accommodating inline WGSL
/// shaders and config patches).
pub const MAX_CONTROL_LINE_BYTES: usize = 1024 * 1024;

/// Maximum outbound ControlPort NDJSON response/event line length (`16 MiB`).
pub const MAX_CONTROL_RESPONSE_BYTES: usize = 16 * 1024 * 1024;

/// Which of the three Stage compositor WGSL shaders is being targeted for live reload/reset.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum StageShaderKind {
    Shapes,
    Quad,
    Cells,
}

impl StageShaderKind {
    /// All three Stage shaders in deterministic order.
    pub const ALL: [Self; 3] = [Self::Shapes, Self::Quad, Self::Cells];

    /// Canonical WGSL filename on disk.
    #[must_use]
    pub const fn file_name(self) -> &'static str {
        match self {
            Self::Shapes => "stage_shapes.wgsl",
            Self::Quad => "stage_quad.wgsl",
            Self::Cells => "stage_cells.wgsl",
        }
    }

    /// Canonical lowercase identifier (`"shapes"`, `"quad"`, `"cells"`).
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Shapes => "shapes",
            Self::Quad => "quad",
            Self::Cells => "cells",
        }
    }

    /// Parse a shader kind case-insensitively by name or filename.
    #[must_use]
    pub fn parse(raw: &str) -> Option<Self> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "shapes" | "stage_shapes" | "stage_shapes.wgsl" => Some(Self::Shapes),
            "quad" | "stage_quad" | "stage_quad.wgsl" => Some(Self::Quad),
            "cells" | "stage_cells" | "stage_cells.wgsl" => Some(Self::Cells),
            _ => None,
        }
    }
}

/// Source payload for [`ControlCommand::ReloadShader`].
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", content = "value", rename_all = "snake_case")]
pub enum ShaderSource {
    /// Inline WGSL source text.
    Inline(String),
    /// Path to a WGSL file on disk.
    Path(String),
    /// Restore the compiled-in embedded WGSL shader.
    ResetBuiltin,
}

/// Live toggleable compositor & HUD debug overlays (`ControlCommand::SetDebugOverlay`).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct DebugOverlayFlags {
    /// Native `glyph-ui` floating performance & telemetry HUD card (`Mod+F1`).
    pub perf_hud: bool,
    /// Outlines around window bounds and local content/titlebar rectangles.
    pub wireframe_bounds: bool,
    /// Projected 3D outlines of each window's oriented `ClipBox`.
    pub clip_boxes: bool,
    /// Interactive `UiHitBox` region outlines on HUD layers and window chrome.
    pub hit_boxes: bool,
    /// Additive translucent overdraw heat visualization across world/HUD draws.
    pub overdraw: bool,
    /// Enable GPU pass timestamp query collection (when device supports `TIMESTAMP_QUERY`).
    pub gpu_timestamps: bool,
}

impl DebugOverlayFlags {
    /// Whether any visual/profiling overlay flag is currently enabled.
    #[must_use]
    pub const fn any(self) -> bool {
        self.perf_hud
            || self.wireframe_bounds
            || self.clip_boxes
            || self.hit_boxes
            || self.overdraw
            || self.gpu_timestamps
    }

    /// Toggle the native `PerfHud` overlay card.
    pub const fn toggle_perf_hud(&mut self) {
        self.perf_hud = !self.perf_hud;
    }
}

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
    /// Stop every terminal of terminal group `group` (`ns`, or `ns@host`): the first call
    /// arms it for 3 s, a second within that stops it through termd.
    StopGroup {
        group: String,
    },
    /// Force-refresh the write-through application launcher cache.
    RefreshAppCache,
    /// Query an optional host adapter by name (e.g. `"fleet"`), keeping `glyph-port` content-agnostic.
    QueryAdapter {
        name: String,
    },
    /// Dump or reset the rolling 7-phase per-frame timing samples and worst-frame breakdown.
    SampleFrames {
        #[serde(default)]
        reset: bool,
        #[serde(default)]
        include_raw: bool,
    },
    /// Full structured output/workspace/window/HUD geometry and provider tree snapshot.
    SurfaceTree,
    /// CPU render-plan summary (`view_proj`, `ComposeStats`, draw slots) for one output.
    DumpScene {
        #[serde(default)]
        output_id: Option<OutputId>,
    },
    /// Offscreen GPU render-to-PNG capture for one output (works even when occluded).
    CaptureOutput {
        #[serde(default)]
        output_id: Option<OutputId>,
        path: String,
    },
    /// Toggle native compositor & HUD debug overlays live.
    SetDebugOverlay {
        flags: DebugOverlayFlags,
    },
    /// Live atomic reload (or reset to built-in) of one Stage WGSL shader.
    ReloadShader {
        shader: StageShaderKind,
        source: ShaderSource,
    },
    /// Focus terminal `id` of group `ns` (`ns@host` for a remote group), or open it beside the
    /// others, as a click on it in the group list does. It takes the keyboard.
    OpenTerminal {
        ns: String,
        id: String,
    },
    /// Return the current authoritative live Stage configuration (`ThemeTokens`, WM, anim, compose).
    GetConfig,
    /// Validate and atomically apply a partial JSON patch to live Stage configuration.
    PatchConfig {
        patch: serde_json::Value,
        #[serde(default)]
        persist: bool,
    },
    /// Return Tier-2 dev UI plugin status (enabled flag, active generation, fallback/error state).
    PluginStatus,
    /// Load or reload a Tier-2 dev UI `cdylib` plugin (requires `--stage-dev-plugins`).
    ReloadPlugin {
        #[serde(default)]
        path: Option<String>,
    },
    /// Revert immediately from any active UI plugin back to compiled-in `glyph-ui`.
    ResetPlugin,
    /// Validate and install or update one declarative live `UiTemplate` HUD overlay card.
    UpsertTemplate {
        template: serde_json::Value,
    },
    /// Remove one installed live `UiTemplate` HUD overlay card by id.
    RemoveTemplate {
        id: String,
    },
    /// List installed live `UiTemplate` overlay cards and visibility state.
    ListTemplates,
    /// Validate and install or update one live telemetry `ProbeRule` alert predicate.
    UpsertProbe {
        probe: serde_json::Value,
    },
    /// Remove one installed telemetry `ProbeRule` by id.
    RemoveProbe {
        id: String,
    },
    /// List installed telemetry probes and their current evaluation status.
    ListProbes,
    /// Open or close the native floating Stage Settings window (optionally selecting a tab:
    /// `"keybindings"`, `"colors"`, `"geometry"`, or `"behavior"`).
    SetSettingsWindow {
        open: bool,
        #[serde(default)]
        tab: Option<String>,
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

/// One bounded diagnostic log/action event surfaced by `ControlCommand::Inspect`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct StageDiagnosticEvent {
    pub seq: u64,
    pub ts_ms: u64,
    pub level: String,
    pub category: String,
    pub message: String,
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
    ConfigReloaded {
        gen: u64,
    },
    ShaderReloaded {
        shader: StageShaderKind,
        gen: u64,
        ok: bool,
        #[serde(skip_serializing_if = "Option::is_none")]
        error: Option<String>,
    },
    DebugOverlayChanged {
        flags: DebugOverlayFlags,
    },
    PluginReloaded {
        gen: u64,
        ok: bool,
        #[serde(skip_serializing_if = "Option::is_none")]
        name: Option<String>,
        #[serde(skip_serializing_if = "Option::is_none")]
        error: Option<String>,
    },
    TemplateUpdated {
        id: String,
        active: bool,
    },
    ProbeTriggered {
        id: String,
        active: bool,
        label: String,
        severity: String,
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
            ControlRequest {
                id: 19,
                command: ControlCommand::SampleFrames {
                    reset: true,
                    include_raw: true,
                },
            },
            ControlRequest {
                id: 20,
                command: ControlCommand::SurfaceTree,
            },
            ControlRequest {
                id: 21,
                command: ControlCommand::DumpScene {
                    output_id: Some(OutputId(2)),
                },
            },
            ControlRequest {
                id: 22,
                command: ControlCommand::DumpScene { output_id: None },
            },
            ControlRequest {
                id: 23,
                command: ControlCommand::CaptureOutput {
                    output_id: Some(OutputId(1)),
                    path: "/tmp/stage-shot.png".to_owned(),
                },
            },
            ControlRequest {
                id: 24,
                command: ControlCommand::GetConfig,
            },
            ControlRequest {
                id: 25,
                command: ControlCommand::PatchConfig {
                    patch: serde_json::json!({"wm": {"gap": 16.0}}),
                    persist: true,
                },
            },
            ControlRequest {
                id: 26,
                command: ControlCommand::ReloadShader {
                    shader: StageShaderKind::Shapes,
                    source: ShaderSource::Path("/tmp/stage_shapes.wgsl".to_owned()),
                },
            },
            ControlRequest {
                id: 27,
                command: ControlCommand::ReloadShader {
                    shader: StageShaderKind::Quad,
                    source: ShaderSource::Inline("@vertex fn vs() {}".to_owned()),
                },
            },
            ControlRequest {
                id: 28,
                command: ControlCommand::ReloadShader {
                    shader: StageShaderKind::Cells,
                    source: ShaderSource::ResetBuiltin,
                },
            },
            ControlRequest {
                id: 29,
                command: ControlCommand::SetDebugOverlay {
                    flags: DebugOverlayFlags {
                        perf_hud: true,
                        wireframe_bounds: true,
                        clip_boxes: false,
                        hit_boxes: true,
                        overdraw: false,
                        gpu_timestamps: true,
                    },
                },
            },
            ControlRequest {
                id: 30,
                command: ControlCommand::PluginStatus,
            },
            ControlRequest {
                id: 31,
                command: ControlCommand::ReloadPlugin {
                    path: Some("/workspace/target/hotreload/libglyph_ui_live.so".to_owned()),
                },
            },
            ControlRequest {
                id: 32,
                command: ControlCommand::ReloadPlugin { path: None },
            },
            ControlRequest {
                id: 33,
                command: ControlCommand::ResetPlugin,
            },
            ControlRequest {
                id: 34,
                command: ControlCommand::UpsertTemplate {
                    template: serde_json::json!({"id": "t1", "root": {"kind": "text"}}),
                },
            },
            ControlRequest {
                id: 35,
                command: ControlCommand::RemoveTemplate {
                    id: "t1".to_owned(),
                },
            },
            ControlRequest {
                id: 36,
                command: ControlCommand::ListTemplates,
            },
            ControlRequest {
                id: 37,
                command: ControlCommand::UpsertProbe {
                    probe: serde_json::json!({"id": "p1", "expr": "fps < 30", "label": "slow"}),
                },
            },
            ControlRequest {
                id: 38,
                command: ControlCommand::RemoveProbe {
                    id: "p1".to_owned(),
                },
            },
            ControlRequest {
                id: 39,
                command: ControlCommand::ListProbes,
            },
            ControlRequest {
                id: 40,
                command: ControlCommand::SetSettingsWindow {
                    open: true,
                    tab: Some("keybindings".to_owned()),
                },
            },
            ControlRequest {
                id: 41,
                command: ControlCommand::SetSettingsWindow {
                    open: false,
                    tab: None,
                },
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
            (
                "shader_reloaded",
                WmEvent::ShaderReloaded {
                    shader: StageShaderKind::Shapes,
                    gen: 2,
                    ok: true,
                    error: None,
                },
            ),
            (
                "shader_reloaded",
                WmEvent::ShaderReloaded {
                    shader: StageShaderKind::Cells,
                    gen: 2,
                    ok: false,
                    error: Some("parse error".to_owned()),
                },
            ),
            ("config_reloaded", WmEvent::ConfigReloaded { gen: 7 }),
            (
                "debug_overlay_changed",
                WmEvent::DebugOverlayChanged {
                    flags: DebugOverlayFlags {
                        perf_hud: true,
                        wireframe_bounds: false,
                        clip_boxes: true,
                        hit_boxes: false,
                        overdraw: true,
                        gpu_timestamps: true,
                    },
                },
            ),
            (
                "plugin_reloaded",
                WmEvent::PluginReloaded {
                    gen: 3,
                    ok: true,
                    name: Some("glyph-ui-live".to_owned()),
                    error: None,
                },
            ),
            (
                "plugin_reloaded",
                WmEvent::PluginReloaded {
                    gen: 4,
                    ok: false,
                    name: None,
                    error: Some("bad abi".to_owned()),
                },
            ),
            (
                "template_updated",
                WmEvent::TemplateUpdated {
                    id: "t1".to_owned(),
                    active: true,
                },
            ),
            (
                "probe_triggered",
                WmEvent::ProbeTriggered {
                    id: "p1".to_owned(),
                    active: true,
                    label: "slow".to_owned(),
                    severity: "warn".to_owned(),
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
