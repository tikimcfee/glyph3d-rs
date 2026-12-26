//! Newline-delimited JSON ControlPort protocol for CLI verbs, state queries, and event streams.

use glyph_wm::{CameraProjection, OutputId, WindowId, WmAction, WorkspaceId};
use serde::{Deserialize, Serialize};

use crate::input::InputEvent;
use crate::live::LiveCommand;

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

/// Partial update to [`DebugOverlayFlags`] (`ControlCommand::PatchDebugOverlay`).
///
/// When `reset` is `true`, all flags are cleared before applying any `Some(_)` overrides.
/// Unspecified (`None`) fields preserve the host's current setting.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct DebugOverlayPatch {
    #[serde(default)]
    pub reset: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub perf_hud: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub wireframe_bounds: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub clip_boxes: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub hit_boxes: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub overdraw: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub gpu_timestamps: Option<bool>,
}

impl DebugOverlayPatch {
    /// Apply this patch to `current`, preserving every field left as `None` (unless `reset`).
    #[must_use]
    pub const fn apply_to(self, current: DebugOverlayFlags) -> DebugOverlayFlags {
        let base = if self.reset {
            DebugOverlayFlags {
                perf_hud: false,
                wireframe_bounds: false,
                clip_boxes: false,
                hit_boxes: false,
                overdraw: false,
                gpu_timestamps: false,
            }
        } else {
            current
        };
        DebugOverlayFlags {
            perf_hud: match self.perf_hud {
                Some(v) => v,
                None => base.perf_hud,
            },
            wireframe_bounds: match self.wireframe_bounds {
                Some(v) => v,
                None => base.wireframe_bounds,
            },
            clip_boxes: match self.clip_boxes {
                Some(v) => v,
                None => base.clip_boxes,
            },
            hit_boxes: match self.hit_boxes {
                Some(v) => v,
                None => base.hit_boxes,
            },
            overdraw: match self.overdraw {
                Some(v) => v,
                None => base.overdraw,
            },
            gpu_timestamps: match self.gpu_timestamps {
                Some(v) => v,
                None => base.gpu_timestamps,
            },
        }
    }
}

/// Split placement direction for [`ControlCommand::SpawnTerminal`].
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SplitDir {
    Vertical,
    Horizontal,
}

/// Operation for [`ControlCommand::ZoomContent`] (`stagectl zoom`).
#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "op", rename_all = "snake_case")]
pub enum ContentZoomOp {
    /// Query the target pane's current font size and scale.
    Get,
    /// Step the target pane's font size up by one increment.
    In,
    /// Step the target pane's font size down by one increment.
    Out,
    /// Clear the target pane's per-pane override back to the Settings default.
    Reset,
    /// Set the target pane's per-pane font size override to `px` logical pixels.
    Set { px: f32 },
}

/// Target selector for [`ControlCommand::ZoomContent`] (`stagectl zoom`).
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum ContentZoomTarget {
    /// Top-most active zoomable pane (File Viewer -> Guide -> focused WM window).
    #[default]
    Focused,
    /// Explicit WM window ID (`--window ID`).
    Window { window: WindowId },
    /// Explicit terminal `<group>/<id>` (or `<id>` in Stage's active group; `--target GROUP/ID`).
    Terminal { target: String },
    /// The floating File / Markdown Viewer modal (`--viewer`).
    Viewer,
    /// The floating Stage User Guide window (`--guide`).
    Guide,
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
        #[serde(default)]
        title: Option<String>,
        #[serde(default)]
        command: Option<Vec<String>>,
        #[serde(default)]
        split: Option<SplitDir>,
        #[serde(default)]
        cwd: Option<String>,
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
    /// Replace all compositor & HUD debug overlays live.
    SetDebugOverlay {
        flags: DebugOverlayFlags,
    },
    /// Partially update compositor & HUD debug overlays, keeping unspecified flags unchanged.
    PatchDebugOverlay {
        patch: DebugOverlayPatch,
    },
    /// Live atomic reload (or reset to built-in) of one Stage WGSL shader.
    ReloadShader {
        shader: StageShaderKind,
        source: ShaderSource,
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
    /// `"keybindings"`, `"colors"`, `"fonts"`, `"geometry"`, or `"behavior"`).
    SetSettingsWindow {
        open: bool,
        #[serde(default)]
        tab: Option<String>,
    },
    /// Switch the active Stage dock sidebar tab (`"workspace"` or `"apps"`).
    SetDockTab {
        tab: String,
    },
    /// Focus an already-open terminal window or attach a hidden terminal from a live group.
    AttachTerminal {
        #[serde(default)]
        group: Option<String>,
        #[serde(default)]
        host: Option<String>,
        id: String,
    },
    /// Set a terminal's shared label in its `g3d-termd` (protocol 1.13), or clear it with an
    /// empty `label`: the terminal of `window`, or `target` (`<group>/<id>`, or an id in Stage's
    /// own group), or the focused terminal when neither is given. Every client that lists the
    /// terminal (Stage's title bar and dock, TinyTab, `g3d`) sees the change.
    RenameTerminal {
        label: String,
        #[serde(default)]
        window: Option<WindowId>,
        #[serde(default)]
        target: Option<String>,
    },
    /// Reset the active output's 3D camera orbit, zoom, and perspective offset to defaults.
    ResetCamera,
    /// Persist the current WM layout and window bindings to disk immediately.
    SaveState,
    /// Toggle the live Command Palette, or open it prefilled with `prefix`.
    TogglePalette {
        #[serde(default)]
        prefix: Option<String>,
    },
    /// Open or close the native floating Stage User Guide window (optionally jumping to a section).
    SetGuideWindow {
        open: bool,
        #[serde(default)]
        section: Option<String>,
    },
    /// Open or close the native floating File / Markdown Viewer modal.
    SetFileViewer {
        open: bool,
        #[serde(default)]
        path: Option<String>,
        #[serde(default)]
        line: Option<u32>,
    },
    /// Open or close the native Fleet Spawn Modal (`"agent"` or `"shell"`, optional target `host`).
    SetSpawnModal {
        open: bool,
        #[serde(default)]
        mode: Option<String>,
        #[serde(default)]
        host: Option<String>,
    },
    /// Query or adjust per-pane live content font-size zoom (`stagectl zoom`).
    ZoomContent {
        op: ContentZoomOp,
        #[serde(default)]
        target: ContentZoomTarget,
    },
    /// A `live` command: guest modules of a Stage that runs as a Relax live session
    /// ([`crate::live`]). A Stage built by rustc answers that it is not live.
    Live {
        command: LiveCommand,
    },
    /// Deliver one synthetic input event ([`crate::input`]) to `output_id` (the active output
    /// when absent) through the entry real window events take. Refused unless Stage was started
    /// with `--stage-allow-input-injection`. The reply names what was delivered and, for a
    /// pointer event, the point and the element under it.
    Input {
        event: InputEvent,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        output_id: Option<OutputId>,
    },
    /// The elements on `output_id` (every output when absent) as a flat table, topmost first:
    /// layer, id, rect in the output's logical pixels, and the text drawn inside the rect.
    ListElements {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        output_id: Option<OutputId>,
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
    /// A resident program changed. `what` is `loaded`, `patched`, `reloaded`, `streamed`,
    /// `refused`, `unloaded`, `kept`, `dropped`, `enabled`, `disabled`, `hook_muted`,
    /// `hook_unmuted`, or `faulted`; `gen` is the generation now running.
    LiveChanged {
        name: String,
        what: String,
        gen: u64,
        #[serde(skip_serializing_if = "Option::is_none")]
        error: Option<String>,
    },
    /// Relax's verdict on one saved edit of Stage's own source, on a Stage that runs as a live
    /// session. `rung` is `patch`, `partial`, `unchanged`, `restart`, `refuse` or `unknown`;
    /// `applied` says the running code is now the saved text; `reasons` carries the compiler's
    /// lines when it is not. `interim` marks a record Relax wrote while a streamed text still
    /// held items back: its refusal, with the reasons, follows.
    LiveTreeEdit {
        seq: u64,
        at_ms: u64,
        rung: String,
        applied: bool,
        files: Vec<String>,
        items: Vec<String>,
        reasons: Vec<String>,
        fns: u64,
        work_ms: f64,
        total_ms: f64,
        verified: bool,
        #[serde(default)]
        interim: bool,
    },
    TemplateUpdated {
        id: String,
        active: bool,
    },
    TemplateClicked {
        id: String,
        hit_id: String,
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

/// Authoritative CLI verb specification for `stagectl`, shared by `stagectl --help` and
/// automated documentation drift checks (`stage_guide_sync`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct StagectlVerbSpec {
    pub verb: &'static str,
    pub syntax: &'static str,
    pub summary: &'static str,
}

/// Complete ordered catalog of `stagectl` subcommands.
pub const STAGECTL_VERBS: &[StagectlVerbSpec] = &[
    StagectlVerbSpec {
        verb: "ping",
        syntax: "ping",
        summary: "Health check",
    },
    StagectlVerbSpec {
        verb: "ports",
        syntax: "ports",
        summary: "List active ControlPort, SurfacePort, Wayland, and provider counts",
    },
    StagectlVerbSpec {
        verb: "snapshot",
        syntax: "snapshot",
        summary: "Dump raw WM state snapshot JSON",
    },
    StagectlVerbSpec {
        verb: "inspect",
        syntax: "inspect",
        summary: "Runtime metrics & telemetry summary",
    },
    StagectlVerbSpec {
        verb: "frames",
        syntax: "frames [--reset] [--raw]",
        summary: "7-phase per-frame timing breakdown",
    },
    StagectlVerbSpec {
        verb: "tree",
        syntax: "tree",
        summary: "Output/workspace/window/HUD geometry & terminal group tree",
    },
    StagectlVerbSpec {
        verb: "scene",
        syntax: "scene [--output ID]",
        summary: "CPU render-plan & draw-slot summary",
    },
    StagectlVerbSpec {
        verb: "shot",
        syntax: "shot <PATH> [--output ID]",
        summary: "Offscreen GPU PNG capture of one output",
    },
    StagectlVerbSpec {
        verb: "wm",
        syntax: "wm <focus|move|close|overview|fit-all|projection|fullscreen|float|tabbed|width|height|full-width|pivot|resize|seam|equalize|consume|expel|ws|reset-camera> [args...]",
        summary: "Drive window focus, splits, resizing, layout, workspaces, overview, and 3D camera",
    },
    StagectlVerbSpec {
        verb: "dispatch",
        syntax: "dispatch <JSON>",
        summary: "Send a raw WmAction JSON object directly to the WM",
    },
    StagectlVerbSpec {
        verb: "spawn",
        syntax: "spawn <term [--split v|h] [--cwd DIR] | repo [PATH] | app <CMD...> | remote <HOST> | stream <ADDR>>",
        summary: "Open a terminal, 3D repo, Wayland app, remote TTY, or pixel stream",
    },
    StagectlVerbSpec {
        verb: "attach",
        syntax: "attach <ID> [--group GROUP] [--host HOST]",
        summary: "Focus an open terminal or re-open a hidden terminal from a live group",
    },
    StagectlVerbSpec {
        verb: "rename",
        syntax: "rename <LABEL> [--window ID | --target GROUP/ID] [--clear]",
        summary: "Set (or clear) a terminal's shared label; the focused terminal by default",
    },
    StagectlVerbSpec {
        verb: "save",
        syntax: "save",
        summary: "Persist the current Stage layout and window bindings immediately",
    },
    StagectlVerbSpec {
        verb: "palette",
        syntax: "palette [PREFIX]",
        summary: "Toggle the Command Palette, or open it prefilled with PREFIX",
    },
    StagectlVerbSpec {
        verb: "config",
        syntax: "config <get | patch <JSON> [--persist]>",
        summary: "Fetch or live-patch Stage configuration (dock, theme, wm, keybinds)",
    },
    StagectlVerbSpec {
        verb: "shader",
        syntax: "shader <reload <shapes|quad|cells> <FILE|-> [--inline] | reset <shapes|quad|cells>>",
        summary: "Live-reload or reset a Stage WGSL shader",
    },
    StagectlVerbSpec {
        verb: "debug",
        syntax: "debug [--perf-hud on|off] [--wireframe on|off] [--clip-boxes on|off] [--hit-boxes on|off] [--overdraw on|off] [--gpu-timestamps on|off] [--off]",
        summary: "Partially update (or clear with --off) compositor debug overlays",
    },
    StagectlVerbSpec {
        verb: "apps",
        syntax: "apps [--refresh]",
        summary: "List cached/running apps (or refresh the launcher cache)",
    },
    StagectlVerbSpec {
        verb: "kill",
        syntax: "kill <PID>",
        summary: "Terminate one tracked launched child PID",
    },
    StagectlVerbSpec {
        verb: "stop-group",
        syntax: "stop-group <GROUP>",
        summary: "Stop every terminal in a group (run twice within 3 s)",
    },
    StagectlVerbSpec {
        verb: "adapter",
        syntax: "adapter <NAME>",
        summary: "Query a named host adapter (e.g. fleet)",
    },
    StagectlVerbSpec {
        verb: "plugin",
        syntax: "plugin <status | reload [PATH] | reset>",
        summary: "Inspect, reload, or reset dev UI plugins",
    },
    StagectlVerbSpec {
        verb: "live",
        syntax: "live <load NAME [FILE|-] [--keep] | stream NAME | unload NAME | enable NAME [--hook HOOK] | disable NAME [--hook HOOK] | eval <CODE|FILE|-> | send NAME TOPIC [PAYLOAD] | keep NAME | drop NAME | list | call NAME [PAYLOAD] | patch PATH [FILE|-] [--keep] | revert PATH>",
        summary: "Resident Rust programs of a live Stage (load, toggle, eval, IPC) and source patches",
    },
    StagectlVerbSpec {
        verb: "template",
        syntax: "template <set <FILE|-> | remove <ID> | list>",
        summary: "Manage declarative Tier-3a HUD overlay cards",
    },
    StagectlVerbSpec {
        verb: "probe",
        syntax: "probe <set <FILE|-> | set --id ID --expr EXPR --label LABEL [...] | remove <ID> | list>",
        summary: "Manage live telemetry alert probes",
    },
    StagectlVerbSpec {
        verb: "settings",
        syntax: "settings <open [TAB] | close>",
        summary: "Open or close Stage Settings (keybindings|colors|fonts|geometry|behavior)",
    },
    StagectlVerbSpec {
        verb: "dock-tab",
        syntax: "dock-tab <workspace|apps>",
        summary: "Switch the active Stage dock sidebar tab",
    },
    StagectlVerbSpec {
        verb: "guide",
        syntax: "guide <open [SECTION] | close>",
        summary: "Open or close the floating in-app Stage User Guide",
    },
    StagectlVerbSpec {
        verb: "viewer",
        syntax: "viewer <open <PATH> [--line N] | close>",
        summary: "Open a local Markdown or text file in the floating viewer modal, or close it",
    },
    StagectlVerbSpec {
        verb: "zoom",
        syntax: "zoom <in|out|reset|get|set <PX>> [--window ID | --target GROUP/ID | --viewer | --guide]",
        summary: "Query or adjust per-pane content font size (terminal, viewer, or guide)",
    },
    StagectlVerbSpec {
        verb: "elements",
        syntax: "elements [--output ID]",
        summary: "Flat table of the UI elements on screen, topmost first: layer, id, rect, label",
    },
    StagectlVerbSpec {
        verb: "input",
        syntax: "input <move <X Y | --id ID> | down|up [X Y | --id ID] [--button left|right|middle] | click [X Y | --id ID] [--button B] [--count N] | scroll <DX> <DY> [--at X Y | --id ID] [--pixels] | key <CHORD> [--press | --release] | text <STRING>> [--output ID]",
        summary: "Synthetic pointer, wheel, key and text input, by point or element id (Stage must run with --stage-allow-input-injection)",
    },
    StagectlVerbSpec {
        verb: "tour",
        syntax: "tour [--step N]",
        summary: "Run the interactive live HUD walkthrough (steps 1-6)",
    },
    StagectlVerbSpec {
        verb: "watch",
        syntax: "watch",
        summary: "Stream WmEvent NDJSON lines until EOF",
    },
];

/// Render [`STAGECTL_VERBS`] as a deterministic Markdown reference table for `docs/stage-guide.md`.
#[must_use]
pub fn render_stagectl_verbs_markdown() -> String {
    let mut out = String::from("| Command | Purpose |\n| --- | --- |\n");
    for spec in STAGECTL_VERBS {
        let syntax = spec.syntax.replace('|', "\\|");
        let summary = spec.summary.replace('|', "\\|");
        out.push_str(&format!("| `stagectl {syntax}` | {summary} |\n"));
    }
    out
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
                id: 401,
                command: ControlCommand::Dispatch {
                    action: WmAction::PivotWindow { dir: Side::Right },
                },
            },
            ControlRequest {
                id: 402,
                command: ControlCommand::Dispatch {
                    action: WmAction::ResizeColumnSeam {
                        left_col: 0,
                        delta_px: 120.0,
                    },
                },
            },
            ControlRequest {
                id: 403,
                command: ControlCommand::Dispatch {
                    action: WmAction::ResizeStackSeam {
                        col: 1,
                        top_idx: 0,
                        delta_px: -48.0,
                    },
                },
            },
            ControlRequest {
                id: 404,
                command: ControlCommand::Dispatch {
                    action: WmAction::ResizeFocusedCoupled {
                        dx_px: 48.0,
                        dy_px: -24.0,
                    },
                },
            },
            ControlRequest {
                id: 405,
                command: ControlCommand::Dispatch {
                    action: WmAction::EqualizeSplits,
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
                    split: Some(SplitDir::Vertical),
                    cwd: Some("/workspace/repo".to_owned()),
                },
            },
            ControlRequest {
                id: 7,
                command: ControlCommand::SpawnTerminal {
                    title: None,
                    command: None,
                    split: None,
                    cwd: None,
                },
            },
            ControlRequest {
                id: 101,
                command: ControlCommand::PatchDebugOverlay {
                    patch: DebugOverlayPatch {
                        reset: false,
                        perf_hud: Some(true),
                        clip_boxes: Some(false),
                        ..DebugOverlayPatch::default()
                    },
                },
            },
            ControlRequest {
                id: 102,
                command: ControlCommand::AttachTerminal {
                    group: Some("work".to_owned()),
                    host: Some("peer".to_owned()),
                    id: "term-1".to_owned(),
                },
            },
            ControlRequest {
                id: 103,
                command: ControlCommand::ResetCamera,
            },
            ControlRequest {
                id: 104,
                command: ControlCommand::SaveState,
            },
            ControlRequest {
                id: 105,
                command: ControlCommand::TogglePalette {
                    prefix: Some("repo ".to_owned()),
                },
            },
            ControlRequest {
                id: 106,
                command: ControlCommand::SetGuideWindow {
                    open: true,
                    section: Some("CLI, Agents & Tour".to_owned()),
                },
            },
            ControlRequest {
                id: 107,
                command: ControlCommand::SetFileViewer {
                    open: true,
                    path: Some("docs/stage-guide.md".to_owned()),
                    line: Some(42),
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
            ControlRequest {
                id: 42,
                command: ControlCommand::Live {
                    command: LiveCommand::Enable {
                        name: "arc_stage".to_owned(),
                        hook: Some("arrange".to_owned()),
                    },
                },
            },
            ControlRequest {
                id: 43,
                command: ControlCommand::Live {
                    command: LiveCommand::Disable {
                        name: "arc_stage".to_owned(),
                        hook: None,
                    },
                },
            },
            ControlRequest {
                id: 44,
                command: ControlCommand::Live {
                    command: LiveCommand::Eval {
                        source: "live::reply(h, \"ok\");".to_owned(),
                    },
                },
            },
            ControlRequest {
                id: 45,
                command: ControlCommand::Live {
                    command: LiveCommand::Send {
                        name: "os_procman".to_owned(),
                        topic: "ping".to_owned(),
                        payload: "from stagectl".to_owned(),
                    },
                },
            },
            ControlRequest {
                id: 46,
                command: ControlCommand::SetDockTab {
                    tab: "apps".to_owned(),
                },
            },
            ControlRequest {
                id: 47,
                command: ControlCommand::SetDockTab {
                    tab: "workspace".to_owned(),
                },
            },
            ControlRequest {
                id: 48,
                command: ControlCommand::ZoomContent {
                    op: ContentZoomOp::In,
                    target: ContentZoomTarget::Focused,
                },
            },
            ControlRequest {
                id: 49,
                command: ControlCommand::ZoomContent {
                    op: ContentZoomOp::Set { px: 24.0 },
                    target: ContentZoomTarget::Window {
                        window: WindowId(3),
                    },
                },
            },
            ControlRequest {
                id: 50,
                command: ControlCommand::ZoomContent {
                    op: ContentZoomOp::Get,
                    target: ContentZoomTarget::Terminal {
                        target: "default/t1".to_owned(),
                    },
                },
            },
            ControlRequest {
                id: 51,
                command: ControlCommand::ZoomContent {
                    op: ContentZoomOp::Reset,
                    target: ContentZoomTarget::Viewer,
                },
            },
            ControlRequest {
                id: 52,
                command: ControlCommand::ZoomContent {
                    op: ContentZoomOp::Out,
                    target: ContentZoomTarget::Guide,
                },
            },
            ControlRequest {
                id: 53,
                command: ControlCommand::Input {
                    event: InputEvent::click_id("dock:tab:apps"),
                    output_id: None,
                },
            },
            ControlRequest {
                id: 54,
                command: ControlCommand::Input {
                    event: InputEvent::key("Mod+K"),
                    output_id: Some(OutputId(2)),
                },
            },
            ControlRequest {
                id: 55,
                command: ControlCommand::ListElements { output_id: None },
            },
            ControlRequest {
                id: 56,
                command: ControlCommand::ListElements {
                    output_id: Some(OutputId(1)),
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

    /// The wire shape of the input commands, as the guide documents it.
    #[test]
    fn input_and_elements_commands_have_the_documented_wire_shape() {
        let cases = [
            (
                ControlCommand::Input {
                    event: InputEvent::click_id("dock:tab:apps"),
                    output_id: None,
                },
                r#"{"id":1,"command":{"type":"input","event":{"kind":"click","id":"dock:tab:apps"}}}"#,
            ),
            (
                ControlCommand::Input {
                    event: InputEvent::move_to(120.0, 48.0),
                    output_id: Some(OutputId(2)),
                },
                r#"{"id":1,"command":{"type":"input","event":{"kind":"pointer_move","x":120.0,"y":48.0},"output_id":2}}"#,
            ),
            (
                ControlCommand::Input {
                    event: InputEvent::text("spawn"),
                    output_id: None,
                },
                r#"{"id":1,"command":{"type":"input","event":{"kind":"text","text":"spawn"}}}"#,
            ),
            (
                ControlCommand::ListElements { output_id: None },
                r#"{"id":1,"command":{"type":"list_elements"}}"#,
            ),
        ];
        for (command, want) in cases {
            let req = ControlRequest { id: 1, command };
            assert_eq!(encode_line(&req).expect("encode").trim_end(), want);
            assert_eq!(decode_request(want).expect("decode"), req);
        }
        // An event Stage does not know is a decode error, not a silent no-op.
        assert!(decode_request(
            r#"{"id":1,"command":{"type":"input","event":{"kind":"swipe","x":1.0,"y":2.0}}}"#
        )
        .is_err());
        assert!(decode_request(r#"{"id":1,"command":{"type":"input"}}"#).is_err());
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
                "template_clicked",
                WmEvent::TemplateClicked {
                    id: "stage-tour".to_owned(),
                    hit_id: "tour:next".to_owned(),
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
            (
                "live_changed",
                WmEvent::LiveChanged {
                    name: "clock".to_owned(),
                    what: "patched".to_owned(),
                    gen: 3,
                    error: None,
                },
            ),
            (
                "live_changed",
                WmEvent::LiveChanged {
                    name: "clock".to_owned(),
                    what: "refused".to_owned(),
                    gen: 3,
                    error: Some("memory/clock.rs:1:1: E0308".to_owned()),
                },
            ),
            (
                "live_changed",
                WmEvent::LiveChanged {
                    name: "arc_stage".to_owned(),
                    what: "disabled".to_owned(),
                    gen: 2,
                    error: None,
                },
            ),
            (
                "live_changed",
                WmEvent::LiveChanged {
                    name: "arc_stage".to_owned(),
                    what: "hook_muted".to_owned(),
                    gen: 2,
                    error: None,
                },
            ),
            (
                "live_tree_edit",
                WmEvent::LiveTreeEdit {
                    seq: 12,
                    at_ms: 1_797_565_729_318,
                    rung: "patch".to_owned(),
                    applied: true,
                    files: vec!["crates/glyph-ui/src/dock/sections.rs".to_owned()],
                    items: vec!["glyph_ui::dock::sections::heading".to_owned()],
                    reasons: Vec::new(),
                    fns: 2,
                    work_ms: 29.5,
                    total_ms: 135.25,
                    verified: true,
                    interim: false,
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

    #[test]
    fn legacy_spawn_terminal_json_without_split_or_cwd_still_decodes() {
        let req = decode_request(
            r#"{"id":42,"command":{"type":"spawn_terminal","title":"sh","command":null}}"#,
        )
        .expect("decode legacy SpawnTerminal");
        assert_eq!(
            req.command,
            ControlCommand::SpawnTerminal {
                title: Some("sh".to_owned()),
                command: None,
                split: None,
                cwd: None,
            }
        );
    }

    #[test]
    fn debug_overlay_patch_preserves_unspecified_flags_and_supports_reset() {
        let base = DebugOverlayFlags {
            perf_hud: true,
            wireframe_bounds: false,
            clip_boxes: true,
            hit_boxes: false,
            overdraw: false,
            gpu_timestamps: true,
        };
        let patched = DebugOverlayPatch {
            wireframe_bounds: Some(true),
            clip_boxes: Some(false),
            ..DebugOverlayPatch::default()
        }
        .apply_to(base);
        assert!(patched.perf_hud);
        assert!(patched.wireframe_bounds);
        assert!(!patched.clip_boxes);
        assert!(!patched.hit_boxes);
        assert!(!patched.overdraw);
        assert!(patched.gpu_timestamps);

        let cleared_then_one = DebugOverlayPatch {
            reset: true,
            overdraw: Some(true),
            ..DebugOverlayPatch::default()
        }
        .apply_to(patched);
        assert_eq!(
            cleared_then_one,
            DebugOverlayFlags {
                overdraw: true,
                ..DebugOverlayFlags::default()
            }
        );
    }

    #[test]
    fn render_stagectl_verbs_markdown_lists_every_verb_deterministically() {
        let md = render_stagectl_verbs_markdown();
        assert!(md.starts_with("| Command | Purpose |\n| --- | --- |\n"));
        for spec in STAGECTL_VERBS {
            assert!(
                md.contains(&format!("`stagectl {}", spec.verb)),
                "missing verb {} in rendered markdown",
                spec.verb
            );
        }
    }
}
