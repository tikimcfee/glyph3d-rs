//! The terminal window ([`TerminalProvider`]): a `term-session` terminal shown as a cell grid,
//! which waits in place, keeping its last screen, while its namespace is down. Connections
//! belong to the app's `TerminalDirectory`; this file also holds the pure helpers around them:
//! key and mouse mapping, sizing, spawn options ([`TerminalSpawner`]), remote destinations
//! ([`parse_remote_tty_target`], reached through the bus's `stream.sock`, never `ssh`) and the
//! boot plan ([`select_boot_terminals`]).

use std::collections::{BTreeMap, HashSet};
use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, Instant};

use glyph_port::{
    CompositorMessage, ContentKind, Modifiers, MouseButton, SurfaceInput, SurfaceMessage,
    SurfaceMeta, SurfaceProvider,
};
use glyph_ui::links::{classify_uri, is_same_host, link_at_byte, resolve_file_ref, LinkKind};
use glyph_wm::{ConfigureSerial, SizeConstraints, SurfaceId};
use term_cells::{rgb, Cell, LogicalCellSpan, MouseTracking, Screen};
use term_session::{
    ClipboardWrite, Key, KeyAction, Mouse, MouseAction, MouseButton as WireMouseButton,
    OptionAsAlt, PanelConnState, Role, SelectionBounds, SelectionMode, SpawnOptions, TakeOptions,
    Target, TerminalSelection, TerminalSession, View,
};

use crate::links::{local_machine_hostname, LinkOrigin, ResolvedTerminalLink};
use crate::live_config::TerminalConfig;

/// Default logical cell pitch `(width, height)` for discrete terminal sizing.
pub const DEFAULT_CELL_SIZE: (f32, f32) = (9.0, 20.0);
/// Default monospace aspect ratio (`MonaspaceNeonVar.ttf`: `1240 / 2290`).
pub const DEFAULT_FONT_ASPECT: f32 = 0.541_484_7;
/// Line-height leading ratio (`20 / 17`) preserving exact `(9.0, 20.0)` at the default `20 px` cell height.
pub const DEFAULT_CELL_LEADING_RATIO: f32 = 20.0 / 17.0;
/// Minimum supported terminal cell height in logical pixels.
pub const MIN_TERMINAL_CELL_HEIGHT: f32 = 12.0;
/// Maximum supported terminal cell height in logical pixels.
pub const MAX_TERMINAL_CELL_HEIGHT: f32 = 48.0;
/// Step size (logical px) for terminal font-size zoom in/out.
pub const TERMINAL_ZOOM_STEP_PX: f32 = 2.0;
/// Minimum pointer travel (logical px) before a left press begins a cell selection drag.
pub const DRAG_SLOP_PX: f32 = 4.0;
/// Maximum interval between consecutive left presses on the same cell to count as a multi-click.
const MULTI_CLICK_TIMEOUT: Duration = Duration::from_millis(400);
const MIN_COLS: u16 = 20;
const MIN_ROWS: u16 = 6;
const MIN_ZOOMED_COLS: u16 = 4;
const MIN_ZOOMED_ROWS: u16 = 2;
/// Baseline physical slot floor (`180 × 120 px`) matching `MIN_SPLIT_COL_PX` so zoomed terminals
/// reflow cleanly inside narrow tiled splits instead of overflowing and clipping right columns.
const BASE_MIN_SLOT_WIDTH_PX: f32 = 180.0;
const BASE_MIN_SLOT_HEIGHT_PX: f32 = 120.0;
const MAX_COLS: u16 = 1024;
const MAX_ROWS: u16 = 512;
const DEFAULT_COLS: u16 = 100;
const DEFAULT_ROWS: u16 = 32;

/// Derive crisp integer-snapped `(cell_w, cell_h)` from `cell_height_px` and live monospace
/// `font_aspect` (`advance / em_height`), preserving ~`1.18×` line leading so `20 px` with
/// `MonaspaceNeon` (`aspect ≈ 0.5415`) produces exact `(9.0, 20.0)`.
#[must_use]
pub fn derive_terminal_cell_size(cell_height_px: f32, font_aspect: f32) -> (f32, f32) {
    let aspect = if font_aspect.is_finite() && font_aspect > 0.2 && font_aspect <= 1.2 {
        font_aspect
    } else {
        DEFAULT_FONT_ASPECT
    };
    let ch = if cell_height_px.is_finite() {
        cell_height_px
            .clamp(MIN_TERMINAL_CELL_HEIGHT, MAX_TERMINAL_CELL_HEIGHT)
            .round()
    } else {
        DEFAULT_CELL_SIZE.1
    };
    let cw = ((ch / DEFAULT_CELL_LEADING_RATIO) * aspect)
        .round()
        .max(5.0);
    (cw, ch)
}

#[must_use]
fn min_cols_for_cell(cw: f32) -> u16 {
    let cw = cw.max(1.0);
    ((BASE_MIN_SLOT_WIDTH_PX / cw).floor() as u16).clamp(MIN_ZOOMED_COLS, MIN_COLS)
}

#[must_use]
fn min_rows_for_cell(ch: f32) -> u16 {
    let ch = ch.max(1.0);
    ((BASE_MIN_SLOT_HEIGHT_PX / ch).floor() as u16).clamp(MIN_ZOOMED_ROWS, MIN_ROWS)
}

/// Convert a logical compositor configure `(width, height)` into discrete terminal `(cols, rows)`.
#[must_use]
pub fn configure_to_cells(width: f32, height: f32, cell_size: (f32, f32)) -> (u16, u16) {
    let cw = cell_size.0.max(1.0);
    let ch = cell_size.1.max(1.0);
    let w = if width.is_finite() { width } else { 0.0 };
    let h = if height.is_finite() { height } else { 0.0 };
    let min_cols = i64::from(min_cols_for_cell(cw));
    let min_rows = i64::from(min_rows_for_cell(ch));
    let cols = ((w / cw).floor() as i64).clamp(min_cols, i64::from(MAX_COLS)) as u16;
    let rows = ((h / ch).floor() as i64).clamp(min_rows, i64::from(MAX_ROWS)) as u16;
    (cols, rows)
}

/// Convert `glyph_port::Modifiers` into W3C modifier names expected by `g3d-termd`.
#[must_use]
pub fn wire_mod_names(mods: Modifiers) -> Vec<String> {
    let mut out = Vec::new();
    if mods.shift {
        out.push("Shift".to_owned());
    }
    if mods.ctrl {
        out.push("Control".to_owned());
    }
    if mods.alt {
        out.push("Alt".to_owned());
    }
    if mods.super_key {
        out.push("Meta".to_owned());
    }
    out
}

/// The W3C `code` sent to termd: the physical code, else the logical key (named keys share
/// their names across both, e.g. `"Enter"`).
#[must_use]
pub fn wire_key_code(code: Option<&str>, key: &str) -> String {
    match code {
        Some(c) if !c.is_empty() => c.to_owned(),
        _ => key.to_owned(),
    }
}

/// Convert `glyph_port::MouseButton` to `termd_client::MouseButton`.
#[must_use]
fn wire_mouse_button(button: MouseButton) -> WireMouseButton {
    match button {
        MouseButton::Left => WireMouseButton::Left,
        MouseButton::Right => WireMouseButton::Right,
        MouseButton::Middle => WireMouseButton::Middle,
        MouseButton::Other(n) => WireMouseButton::Extra(n.min(u16::from(u8::MAX)) as u8),
    }
}

/// Build discrete cell [`SizeConstraints`] for a terminal surface.
#[must_use]
pub fn terminal_constraints(cell_size: (f32, f32)) -> SizeConstraints {
    let cw = cell_size.0.max(1.0);
    let ch = cell_size.1.max(1.0);
    SizeConstraints {
        min_width: cw * f32::from(min_cols_for_cell(cw)),
        min_height: ch * f32::from(min_rows_for_cell(ch)),
        max_width: None,
        max_height: None,
        step_x: Some(cw),
        step_y: Some(ch),
        aspect_ratio: None,
    }
}

/// Environment overrides for Stage terminals attached to a nested Wayland compositor:
/// routes GUI toolkits into `wayland_display` (and optional `runtime_dir`) while explicitly
/// unsetting outer-session variables (`DISPLAY`, `WAYLAND_SOCKET`, `XDG_ACTIVATION_TOKEN`,
/// `DESKTOP_STARTUP_ID`) so apps launched from Stage never escape to an outer X11 or Wayland
/// session.
#[must_use]
pub fn nested_wayland_terminal_env(
    wayland_display: &str,
    runtime_dir: Option<&std::path::Path>,
) -> BTreeMap<String, Option<String>> {
    let mut env: BTreeMap<String, Option<String>> = [
        ("WAYLAND_DISPLAY", Some(wayland_display.to_owned())),
        ("XDG_SESSION_TYPE", Some("wayland".to_owned())),
        ("QT_QPA_PLATFORM", Some("wayland".to_owned())),
        ("GDK_BACKEND", Some("wayland".to_owned())),
        ("MOZ_ENABLE_WAYLAND", Some("1".to_owned())),
        ("SDL_VIDEODRIVER", Some("wayland".to_owned())),
        ("WINIT_UNIX_BACKEND", Some("wayland".to_owned())),
        ("ELECTRON_OZONE_PLATFORM_HINT", Some("wayland".to_owned())),
        ("NIXOS_OZONE_WL", Some("1".to_owned())),
        ("DISPLAY", None),
        ("WAYLAND_SOCKET", None),
        ("XDG_ACTIVATION_TOKEN", None),
        ("DESKTOP_STARTUP_ID", None),
    ]
    .into_iter()
    .map(|(k, v)| (k.to_owned(), v))
    .collect();
    if let Some(dir) = runtime_dir {
        env.insert(
            "XDG_RUNTIME_DIR".to_owned(),
            Some(dir.to_string_lossy().into_owned()),
        );
    }
    env
}

/// Environment overrides for Stage-spawned local terminals: combines the nested Wayland toolkit
/// environment (when `wayland_display` is active) with `GLYPH_STAGE_SOCKET` set to the active
/// `ControlPort` socket path (or explicitly unset when `control_socket` is `None`).
#[must_use]
pub fn stage_terminal_env(
    wayland_display: Option<&str>,
    runtime_dir: Option<&std::path::Path>,
    control_socket: Option<&std::path::Path>,
) -> BTreeMap<String, Option<String>> {
    let mut env = match wayland_display {
        Some(display) => nested_wayland_terminal_env(display, runtime_dir),
        None => BTreeMap::new(),
    };
    env.insert(
        "GLYPH_STAGE_SOCKET".to_owned(),
        control_socket.map(|p| p.to_string_lossy().into_owned()),
    );
    env
}

/// Namespace a bare `<host>` remote destination opens: every host's standard shell namespace.
pub const DEFAULT_REMOTE_NAMESPACE: &str = "default";

/// A remote terminal destination: `<host>` (namespace [`DEFAULT_REMOTE_NAMESPACE`]),
/// `<host>/<ns>`, or `<host>/<ns>/<terminal_id>` (attach to that existing terminal).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RemoteTtyTarget {
    pub host: String,
    pub ns: String,
    pub term_id: Option<String>,
}

impl RemoteTtyTarget {
    /// `host/ns` or `host/ns/terminal_id`.
    #[must_use]
    pub fn label(&self) -> String {
        match &self.term_id {
            Some(id) => format!("{}/{}/{id}", self.host, self.ns),
            None => format!("{}/{}", self.host, self.ns),
        }
    }
}

/// One path segment of a remote destination: termd's name rule (1 to 64 bytes of
/// `[A-Za-z0-9._-]`), and never `.`, `..` or a leading `-`.
fn validate_remote_segment(what: &str, seg: &str) -> Result<(), String> {
    termd_client::validate_name(what, seg).map_err(|e| format!("remote tty: {e}"))?;
    if seg == "." || seg == ".." || seg.starts_with('-') {
        return Err(format!(
            "remote tty: {what} {seg:?} may not be '.', '..' or start with '-'"
        ));
    }
    Ok(())
}

/// Parse `<host>`, `<host>/<ns>` or `<host>/<ns>/<terminal_id>`.
pub fn parse_remote_tty_target(dest: &str) -> Result<RemoteTtyTarget, String> {
    let dest = dest.trim();
    let parts: Vec<&str> = dest.split('/').collect();
    let (host, ns, term_id) = match parts.as_slice() {
        [host] => (*host, DEFAULT_REMOTE_NAMESPACE, None),
        [host, ns] => (*host, *ns, None),
        [host, ns, id] => (*host, *ns, Some(*id)),
        _ => {
            return Err(format!(
                "remote tty: {dest:?} is not <host>, <host>/<ns> or <host>/<ns>/<terminal_id>"
            ))
        }
    };
    validate_remote_segment("host", host)?;
    validate_remote_segment("namespace", ns)?;
    if let Some(id) = term_id {
        validate_remote_segment("terminal id", id)?;
    }
    Ok(RemoteTtyTarget {
        host: host.to_owned(),
        ns: ns.to_owned(),
        term_id: term_id.map(str::to_owned),
    })
}

/// The local bus's `stream.sock`, in order: `GLYPH_BUS_STREAM_SOCK`, `fallback` (the fleet's,
/// [`fleet_client::Fleet::stream_socket`]), then, with no fleet, beside `control.sock`
/// (`GLYPH_BUS_CONTROL_SOCKET`, else [`fleet_client::control_socket_for`] the installed `agent`).
#[must_use]
pub fn resolve_bus_stream_socket(fallback: Option<PathBuf>) -> Option<PathBuf> {
    let env_path = |name: &str| {
        std::env::var_os(name)
            .filter(|v| !v.is_empty())
            .map(PathBuf::from)
    };
    if let Some(p) = env_path("GLYPH_BUS_STREAM_SOCK") {
        return Some(p);
    }
    if fallback.is_some() {
        return fallback;
    }
    env_path("GLYPH_BUS_CONTROL_SOCKET")
        .or_else(|| fleet_client::control_socket_for(&fleet_client::find_agent_binary()))
        .map(|control| control.with_file_name("stream.sock"))
}

/// Pure decision produced by [`select_boot_terminals`] for state-aware boot adoption.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BootAdoptPlan {
    /// Sorted live `termd_id`s to attach and open on Stage.
    pub adopt_ids: Vec<String>,
    /// Number of live terminals left detached in `g3d-termd` (shown in the dock `HIDDEN` list).
    pub hidden_count: usize,
    /// Whether Stage should spawn one fresh initial shell.
    pub spawn_initial: bool,
}

/// Decide which live `g3d-termd` terminals to open on boot given `listed_ids` and an optional set
/// of `saved_termd_ids` from the persisted state file for this namespace.
///
/// - When `saved_termd_ids` is `None` (no valid state file for this namespace): preserve first-run
///   behavior — adopt every live terminal in sorted order, or spawn one fresh shell if none exist.
/// - When `saved_termd_ids` is `Some(saved)`: adopt ONLY live terminals present in `saved`
///   (sorted), leaving unmatched live terminals detached so they appear in `HIDDEN` instead of
///   resurrecting onto Workspace 1:
///   - If any saved terminal is alive: adopt those and do not spawn.
///   - If none are alive and `!saved.is_empty()` (every previously open terminal exited): spawn
///     one fresh shell.
///   - If `saved.is_empty()` and `listed_ids.is_empty()` (empty namespace): spawn one fresh shell.
///   - If `saved.is_empty()` and `!listed_ids.is_empty()` (user hid all terminals before exiting):
///     open cleanly with zero terminal windows rather than resurrecting hidden PTYs or spawning a
///     spurious shell.
#[must_use]
pub fn select_boot_terminals(
    listed_ids: &[String],
    saved_termd_ids: Option<&HashSet<String>>,
) -> BootAdoptPlan {
    let mut sorted_ids: Vec<String> = listed_ids.to_vec();
    sorted_ids.sort();
    sorted_ids.dedup();

    match saved_termd_ids {
        None => {
            if sorted_ids.is_empty() {
                BootAdoptPlan {
                    adopt_ids: Vec::new(),
                    hidden_count: 0,
                    spawn_initial: true,
                }
            } else {
                BootAdoptPlan {
                    adopt_ids: sorted_ids,
                    hidden_count: 0,
                    spawn_initial: false,
                }
            }
        }
        Some(saved) => {
            let adopt_ids: Vec<String> = sorted_ids
                .iter()
                .filter(|id| saved.contains(*id))
                .cloned()
                .collect();
            let hidden_count = sorted_ids.len().saturating_sub(adopt_ids.len());
            let spawn_initial =
                adopt_ids.is_empty() && (!saved.is_empty() || sorted_ids.is_empty());
            BootAdoptPlan {
                adopt_ids,
                hidden_count,
                spawn_initial,
            }
        }
    }
}

/// Ids and spawn options for the terminals this Stage creates.
#[derive(Debug, Default)]
pub struct TerminalSpawner {
    next_idx: u64,
    /// Environment for local terminals: `Some(v)` sets a variable, `None` unsets it.
    env: BTreeMap<String, Option<String>>,
}

impl TerminalSpawner {
    /// Variables every local terminal spawned from now on gets (`None` unsets one), e.g. the
    /// nested compositor's `WAYLAND_DISPLAY`, so GUI apps started there open in Stage.
    pub fn set_env(&mut self, env: BTreeMap<String, Option<String>>) {
        self.env = env;
    }

    /// A fresh terminal id, unique to this Stage process.
    pub fn next_id(&mut self) -> String {
        self.next_idx += 1;
        format!("stage-{}-{}", std::process::id(), self.next_idx)
    }

    fn normalize_local_cwd(cwd: Option<String>) -> Option<String> {
        cwd.and_then(|dir| {
            let trimmed = dir.trim();
            if trimmed.is_empty() {
                return None;
            }
            let expanded = crate::palette::expand_tilde_path(trimmed);
            expanded
                .is_absolute()
                .then(|| expanded.to_string_lossy().into_owned())
        })
    }

    /// Options for a local terminal: `command` (or the login shell) in `cwd`, with the env.
    /// Leading `~` / `~/...` is expanded locally so `g3d-termd` always receives an absolute path
    /// (or `None` for the daemon's default `$HOME`).
    #[must_use]
    pub fn local(
        &self,
        id: String,
        command: Option<Vec<String>>,
        cwd: Option<String>,
    ) -> SpawnOptions {
        let mut opts = Self::remote(id, command);
        opts.cwd = Self::normalize_local_cwd(cwd);
        if !self.env.is_empty() {
            opts.env = Some(self.env.clone());
        }
        opts
    }

    /// Options for a local terminal in a *foreign* (non-home) namespace: passes `command` and
    /// `cwd`, but omits this Stage's `WAYLAND_DISPLAY` and `GLYPH_STAGE_SOCKET` so another Stage
    /// adopting that namespace never receives terminals pointing back at this Stage's sockets.
    #[must_use]
    pub fn foreign_local(
        &self,
        id: String,
        command: Option<Vec<String>>,
        cwd: Option<String>,
    ) -> SpawnOptions {
        let mut opts = Self::remote(id, command);
        opts.cwd = Self::normalize_local_cwd(cwd);
        opts
    }

    /// Options for a terminal on another host: the local env (this display) means nothing there.
    #[must_use]
    pub fn remote(id: String, command: Option<Vec<String>>) -> SpawnOptions {
        Self::remote_with_cwd(id, command, None)
    }

    /// Options for a terminal on another host with an optional absolute working directory (`/...`
    /// on that host). `None`, empty strings, and `"~"` omit `cwd` (`None`) so the remote
    /// `g3d-termd` opens in that host's `$HOME` instead of rejecting a literal tilde.
    #[must_use]
    pub fn remote_with_cwd(
        id: String,
        command: Option<Vec<String>>,
        cwd: Option<String>,
    ) -> SpawnOptions {
        let mut opts = SpawnOptions::shell(id, DEFAULT_COLS, DEFAULT_ROWS);
        opts.argv = command.filter(|argv| !argv.is_empty());
        opts.cwd = cwd.and_then(|dir| {
            let trimmed = dir.trim();
            (!trimmed.is_empty() && trimmed != "~").then(|| trimmed.to_owned())
        });
        opts
    }
}

/// Action chosen by macOS legacy (`kitty_keyboard == 0`) terminal editing rules.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum MacosLegacyKeyAction {
    /// Forward normally as a `Key` event to `g3d-termd`.
    Forward,
    /// Emit raw legacy bytes instead of a `Key` event (press / repeat only).
    SendBytes(&'static [u8]),
    /// Suppress the event so unbound `Cmd+<char>` never leaks raw text into a legacy shell.
    Suppress,
}

/// Returns `true` when W3C logical `key` names a standalone modifier / lock key whose press should
/// not dismiss an active text selection.
#[must_use]
pub(crate) fn is_modifier_key_name(key: &str) -> bool {
    matches!(
        key,
        "Shift"
            | "Control"
            | "Alt"
            | "Meta"
            | "Super"
            | "AltGraph"
            | "CapsLock"
            | "NumLock"
            | "ScrollLock"
            | "Fn"
            | "Hyper"
            | "Symbol"
    )
}

/// Evaluate macOS legacy (`kitty_keyboard == 0`) terminal editing chords:
/// - `Option+Left` / `Option+Right` -> `\x1bb` / `\x1bf` (backward / forward word)
/// - `Cmd+Backspace` -> `\x15` (kill line backward)
/// - unbound `Cmd+Left` / `Cmd+Right` -> `\x01` / `\x05` (beginning / end of line)
/// - unbound `Cmd+<char>` (no `Ctrl`/`Alt`) -> suppressed so raw letters never leak to the shell.
///
/// Inactive on non-macOS hosts or whenever the application enabled Kitty keyboard protocol
/// (`kitty_keyboard != 0`).
#[expect(
    clippy::too_many_arguments,
    reason = "pure testable helper evaluating macOS legacy key rules across OS, mode, and wire key fields"
)]
#[must_use]
pub(crate) fn macos_legacy_key_action(
    is_macos: bool,
    kitty_keyboard: u8,
    pressed: bool,
    key: &str,
    code: Option<&str>,
    text: Option<&str>,
    mods: Modifiers,
    option_as_alt: OptionAsAlt,
) -> MacosLegacyKeyAction {
    if !is_macos || kitty_keyboard != 0 {
        return MacosLegacyKeyAction::Forward;
    }

    if mods.alt && !mods.ctrl && !mods.super_key && !mods.shift {
        if key == "ArrowLeft" || code == Some("ArrowLeft") {
            return if pressed {
                MacosLegacyKeyAction::SendBytes(b"\x1bb")
            } else {
                MacosLegacyKeyAction::Suppress
            };
        }
        if key == "ArrowRight" || code == Some("ArrowRight") {
            return if pressed {
                MacosLegacyKeyAction::SendBytes(b"\x1bf")
            } else {
                MacosLegacyKeyAction::Suppress
            };
        }
    }

    if mods.super_key && !mods.ctrl {
        if !mods.alt && !mods.shift {
            if key == "Backspace" || code == Some("Backspace") {
                return if pressed {
                    MacosLegacyKeyAction::SendBytes(b"\x15")
                } else {
                    MacosLegacyKeyAction::Suppress
                };
            }
            if key == "ArrowLeft" || code == Some("ArrowLeft") {
                return if pressed {
                    MacosLegacyKeyAction::SendBytes(b"\x01")
                } else {
                    MacosLegacyKeyAction::Suppress
                };
            }
            if key == "ArrowRight" || code == Some("ArrowRight") {
                return if pressed {
                    MacosLegacyKeyAction::SendBytes(b"\x05")
                } else {
                    MacosLegacyKeyAction::Suppress
                };
            }
        }
        let suppresses_char = !mods.alt || option_as_alt == OptionAsAlt::False;
        let is_char = !is_modifier_key_name(key)
            && (text.is_some_and(|t| !t.is_empty()) || key.chars().count() == 1);
        if suppresses_char && is_char {
            return MacosLegacyKeyAction::Suppress;
        }
    }

    MacosLegacyKeyAction::Forward
}

#[derive(Clone, Copy, Debug, PartialEq)]
enum PointerCapture {
    None,
    /// Press was forwarded to a `MouseTracking` TUI.
    Tui(MouseButton),
    /// Press on an unfocused `MouseTracking` TUI: suppressed until release so clicking to focus
    /// never injects a stray click into the TUI.
    SuppressedUnfocused(MouseButton),
    /// Left press waiting to cross [`DRAG_SLOP_PX`] before beginning cell selection.
    SelectionArmed {
        start_px: (f32, f32),
        start_frac: (f64, f64),
        block: bool,
    },
    /// Active drag selection (Cell, Word, or Line).
    Selecting,
}

#[cfg(test)]
#[derive(Clone, Debug, PartialEq)]
pub(crate) enum MockSent {
    Key(Key),
    Input(Vec<u8>),
    Paste(String),
    Mouse(Mouse),
    View(View),
    Resize(u16, u16),
    TakeAndResize(u16, u16, TakeOptions),
    Visibility(bool),
    SetPace(u16),
}

enum TerminalBackend {
    Live(Box<TerminalSession>),
    /// Not attached: its namespace is down, or an attach or spawn is under way. Keeps the last
    /// screen, with why on its bottom row.
    Waiting {
        why: String,
    },
    /// In-memory mock session used only by unit tests to inspect emitted wire events.
    #[cfg(test)]
    Mock {
        handle: u32,
        role: Role,
        reconnecting: bool,
        modes: term_cells::Modes,
        sent: Vec<MockSent>,
        pending_refusal: bool,
        pending_screens: std::collections::VecDeque<Screen>,
    },
}

/// Snapshot extracted from a live `TerminalSession` during `poll()` before updating
/// `cached_screen` (avoids borrowing `self.backend` across `&mut self`).
struct LivePollUpdate {
    screen_arc: Option<Arc<Screen>>,
    generation: u64,
    scrollback_offset: u64,
    alt_screen: bool,
    fill_delta: Option<term_session::ScreenFillDelta>,
}

/// Terminal surface provider implementing [`glyph_port::SurfaceProvider`]. One window, one
/// terminal (`target` and `id`) for its whole life: it waits while its namespace is down and
/// reattaches in place.
pub struct TerminalProvider {
    surface_id: SurfaceId,
    meta: SurfaceMeta,
    /// The shared label termd holds for this terminal (empty: none). The window shows it in
    /// place of [`Self::program_title`]; termd owns it, this is the last value it listed.
    label: String,
    /// The program's own title (OSC), or the one the window opened with, or the terminal id.
    program_title: String,
    /// Authoritative cell pitch (logical px) used for rendering, hit-testing, `desired_cells`,
    /// `SizeConstraints`, and outgoing PTY `send_size` (updated immediately on every zoom or
    /// config change — zero debounce or split staging).
    cell_size: (f32, f32),
    /// Live monospace character aspect (`StageFontMetrics::aspect`), used to keep `(cw, ch)` true
    /// when font size changes.
    font_aspect: f32,
    /// Optional per-pane font-size override (logical cell height in px, `12..=48`). When `None`,
    /// this terminal follows `self.config.cell_height`. Stepping or setting back to the current
    /// default clears this back to `None`.
    font_size_override: Option<f32>,
    /// Whether `self.meta.constraints` changed and must be emitted via `SurfaceMessage::UpdateMeta`.
    constraints_dirty: bool,
    /// Set when `cell_size` changed so the next `poll()` emits `SurfaceMessage::Commit` with the
    /// updated `committed_size` even if no PTY screen frame arrived yet.
    cell_size_dirty: bool,
    /// Synchronous zero-timer staging flag set when `set_config_deferred_resize`,
    /// `set_font_aspect_deferred_resize`, or floating zoom defers `send_size` across one
    /// `drain_wm_effects()` call so layout + font-size edits emit 1 resize instead of 2 and
    /// preserve focused `ExplicitFocus` ownership.
    pending_font_size_resize: bool,
    target: Target,
    /// Whether `target` is this Stage's own locked home namespace (`self.terms.local`).
    home_namespace: bool,
    /// Whether this Stage runs with `--stage-isolated` (keeps foreign-namespace terminals strictly
    /// vacant-only durable even on explicit focus so an isolated Stage never steals ownership from
    /// the primary Stage).
    isolated: bool,
    id: String,
    /// How to spawn this terminal, until it has first attached: a window whose spawn could not
    /// run yet (termd down or missing) spawns again when its namespace is live.
    unborn: Option<Box<SpawnOptions>>,
    backend: TerminalBackend,
    /// The last screen shown (a live screen, or the kept one while waiting).
    cached_screen: Arc<Screen>,
    /// The last live screen (blank before one), which a kept screen's status line goes over.
    kept_base: Arc<Screen>,
    last_screen_gen: u64,
    last_screen_id: u64,
    /// A kill is under way: the window keeps its last screen and says so.
    closing: bool,
    /// A kept screen (waiting or closing) changed and is not committed yet.
    kept_dirty: bool,
    commit_serial: u64,
    content_gen: u64,
    pending_ack: Option<ConfigureSerial>,
    last_configure_size: Option<(f32, f32)>,
    desired_cells: (u16, u16),
    last_sent_cells: (u16, u16),
    scroll_accum: f32,
    focused: bool,
    pointer_capture: PointerCapture,
    last_mouse_cell: Option<(u16, u16)>,
    last_click_at: Option<Instant>,
    last_click_cell: Option<(u16, u16)>,
    click_count: u8,
    config: TerminalConfig,
    active_option_as_alt: OptionAsAlt,
    selection: TerminalSelection,
    selection_dirty: bool,
    displayed_scrollback_offset: u64,
    pending_scrollback_shift: bool,
    last_alt_screen: bool,
    pending_copy_on_select: Option<String>,
    pending_middle_paste: bool,
    pending_clipboard_writes: Vec<ClipboardWrite>,
    unregistered: bool,
    registered_emitted: bool,
    /// Last visibility state sent to the live backend (used by `StageApp::sync_terminal_visibility`
    /// to keep `Op::Suspend` dispatch strictly idempotent).
    last_visible_sent: Option<bool>,
    /// Last `pace_hz` established on the live backend via `Subscribe.pace_hz` or `Op::SetPace`
    /// (used by `StageApp::sync_terminal_pace_hz` to avoid duplicate RPCs).
    last_pace_hz_sent: Option<u16>,
    /// Earliest unanswered non-modifier key press/repeat, paste, or input timestamp on this
    /// terminal (not overwritten while active, so bursts measure from the earliest key).
    pending_key_at: Option<Instant>,
    /// True once a fresh `CELLS` commit arrived after `pending_key_at` (within
    /// [`MAX_UNANSWERED_KEY_AGE`]), so `key_to_present` records only real key->echo->present
    /// cycles rather than unrelated presents or silent/swallowed keys.
    pending_key_echoed: bool,
    /// Earliest unpresented fresh `CELLS` commit timestamp on this terminal.
    pending_cells_at: Option<Instant>,
    #[cfg(test)]
    pending_test_meta: Option<(Option<String>, Option<bool>)>,
}

/// Upper bound on how long an unanswered (not-yet-echoed) key waits for a `CELLS` echo before
/// expiring as a silent / non-echoing key (e.g. `Escape`, `Backspace` on an empty prompt,
/// `ArrowDown` at EOF), so it cannot taint a later real keypress or unrelated background output.
const MAX_UNANSWERED_KEY_AGE: Duration = Duration::from_millis(500);

/// Upper bound on how long an already-echoed key or unpresented `CELLS` commit stays eligible for
/// `key_to_present` / `cells_to_present` latency attribution before expiring as stale (capturing
/// genuine long Stage render stalls once an echo has arrived).
const MAX_PENDING_LATENCY_AGE: Duration = Duration::from_secs(5);

/// What a terminal's title bar shows: its shared label, else the program's title.
fn shown_title<'a>(label: &'a str, program_title: &'a str) -> &'a str {
    if label.is_empty() {
        program_title
    } else {
        label
    }
}

/// What triggered a resize/take attempt on an attached (`Role::Attach`) terminal.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum AttachResizeTrigger {
    /// Layout change (`Configure`, initial `attach`, or `cell_height` change) — focused or
    /// unfocused (sidebar toggle, split, divider drag, move).
    PassiveConfigure,
    /// Explicit user focus into this terminal window (`Focus { focused: true }`).
    ExplicitFocus,
}

/// Durable `take` policy for an attached (`Role::Attach`) terminal — zero transient leases.
///
/// - [`AttachResizeTrigger::PassiveConfigure`] (focused or unfocused layout changes): requests
///   vacant-only durable ownership (`if_vacant: true, transient: false, size: Some((cols, rows))`)
///   so any unowned terminal (including `agents/*` and restored panes) immediately adopts the
///   layout size and stays owned on blur, while leaving actively owned terminals untouched.
/// - [`AttachResizeTrigger::ExplicitFocus`]:
///   - Isolated Stage (`isolated == true`) on a foreign namespace (`home_namespace == false`):
///     stays strictly vacant-only durable (`if_vacant: true, transient: false`) so an isolated
///     Stage never steals durable ownership from the primary Stage.
///   - Home namespace OR primary (`!isolated`) Stage: takes durable ownership
///     (`TakeOptions::default()`, `if_vacant: false, transient: false`).
#[must_use]
pub(crate) fn attach_take_options(
    home_namespace: bool,
    isolated: bool,
    trigger: AttachResizeTrigger,
    cols: u16,
    rows: u16,
) -> TakeOptions {
    let vacant_only = match trigger {
        AttachResizeTrigger::PassiveConfigure => true,
        AttachResizeTrigger::ExplicitFocus => isolated && !home_namespace,
    };
    if vacant_only {
        TakeOptions {
            size: Some((cols, rows)),
            if_vacant: true,
            transient: false,
            ..TakeOptions::default()
        }
    } else {
        TakeOptions::default()
    }
}

impl TerminalProvider {
    /// A window for terminal `id` in `target` that is not attached yet, saying `why`.
    #[must_use]
    pub fn waiting(
        surface_id: SurfaceId,
        target: Target,
        id: String,
        title: Option<String>,
        why: &str,
        cell_size: (f32, f32),
    ) -> Self {
        let title = title
            .filter(|t| !t.trim().is_empty())
            .unwrap_or_else(|| id.clone());
        let base = Screen::new(DEFAULT_COLS, DEFAULT_ROWS);
        let screen = with_status_line(&base, why);
        let meta = SurfaceMeta {
            title: title.clone(),
            app_id: "glyph.terminal".to_owned(),
            kind: ContentKind::CellGrid,
            constraints: terminal_constraints(cell_size),
            initial_depth: 0.0,
            takes_key_focus: true,
        };
        Self {
            surface_id,
            meta,
            label: String::new(),
            program_title: title,
            cell_size,
            font_aspect: DEFAULT_FONT_ASPECT,
            font_size_override: None,
            constraints_dirty: false,
            cell_size_dirty: false,
            pending_font_size_resize: false,
            target,
            home_namespace: true,
            isolated: false,
            id,
            unborn: None,
            backend: TerminalBackend::Waiting {
                why: why.to_owned(),
            },
            last_screen_gen: screen.generation,
            last_screen_id: screen.screen_id,
            cached_screen: Arc::new(screen),
            kept_base: Arc::new(base),
            closing: false,
            kept_dirty: true,
            commit_serial: 0,
            content_gen: 1,
            pending_ack: None,
            last_configure_size: None,
            desired_cells: (DEFAULT_COLS, DEFAULT_ROWS),
            last_sent_cells: (DEFAULT_COLS, DEFAULT_ROWS),
            scroll_accum: 0.0,
            focused: false,
            pointer_capture: PointerCapture::None,
            last_mouse_cell: None,
            last_click_at: None,
            last_click_cell: None,
            click_count: 0,
            config: TerminalConfig::default(),
            active_option_as_alt: OptionAsAlt::Auto,
            selection: TerminalSelection::new(),
            selection_dirty: false,
            displayed_scrollback_offset: 0,
            pending_scrollback_shift: false,
            last_alt_screen: false,
            pending_copy_on_select: None,
            pending_middle_paste: false,
            pending_clipboard_writes: Vec::new(),
            unregistered: false,
            registered_emitted: false,
            last_visible_sent: None,
            last_pace_hz_sent: None,
            pending_key_at: None,
            pending_key_echoed: false,
            pending_cells_at: None,
            #[cfg(test)]
            pending_test_meta: None,
        }
    }

    /// A window for a terminal not spawned yet, which `opts` creates (its id is the window's).
    #[must_use]
    pub fn unborn(
        surface_id: SurfaceId,
        target: Target,
        opts: SpawnOptions,
        title: Option<String>,
        why: &str,
        cell_size: (f32, f32),
    ) -> Self {
        let mut term = Self::waiting(surface_id, target, opts.id.clone(), title, why, cell_size);
        term.unborn = Some(Box::new(opts));
        term
    }

    /// How to spawn this terminal, while it has never attached.
    #[must_use]
    pub fn spawn_options(&self) -> Option<&SpawnOptions> {
        self.unborn.as_deref()
    }

    /// Update the predicted initial `(cols, rows)` for an unborn terminal before `dir.spawn` runs
    /// (and keep its waiting placeholder grid aligned with that predicted slot size).
    pub fn set_spawn_size(&mut self, cols: u16, rows: u16) {
        let cols = cols.clamp(MIN_ZOOMED_COLS, MAX_COLS);
        let rows = rows.clamp(MIN_ZOOMED_ROWS, MAX_ROWS);
        self.desired_cells = (cols, rows);
        if let Some(opts) = self.unborn.as_deref_mut() {
            opts.cols = cols;
            opts.rows = rows;
        }
        if let TerminalBackend::Waiting { why } = &self.backend {
            let why = why.clone();
            if self.kept_base.cols != cols || self.kept_base.rows != rows {
                self.kept_base = Arc::new(Screen::new(cols, rows));
                self.label_kept_screen(&why);
            }
        }
    }

    /// Sets the shared label termd listed for this terminal (`""`: none). Returns the window's
    /// new title when that changed it: the label when there is one, else the program's title.
    pub fn set_label(&mut self, label: &str) -> Option<String> {
        label.trim().clone_into(&mut self.label);
        let shown = shown_title(&self.label, &self.program_title);
        if shown == self.meta.title {
            return None;
        }
        self.meta.title = shown.to_owned();
        Some(self.meta.title.clone())
    }

    /// The shared label (empty: none).
    #[must_use]
    pub fn label(&self) -> &str {
        &self.label
    }

    /// Whether the program asked for mouse reports, so a click in its body is the program's.
    #[must_use]
    pub fn reports_mouse(&self) -> bool {
        self.backend_modes().mouse != MouseTracking::Off
    }

    /// Shows `session` in this window, in place, and asks for the window's size.
    pub fn attach(&mut self, session: TerminalSession) {
        self.unborn = None;
        // The next poll commits the live screen and reports a title change.
        self.displayed_scrollback_offset = session.scrollback().offset;
        self.pending_scrollback_shift = false;
        self.last_alt_screen = session.modes().alt_screen;
        let initial_dims = (session.screen().cols, session.screen().rows);
        let initial_pace_hz = session.pace_hz();
        let already_sized_owner = session.role() == Role::Own && initial_dims == self.desired_cells;
        self.backend = TerminalBackend::Live(Box::new(session));
        // Fresh `SUBSCRIBE` starts unsuspended at `initial_pace_hz`.
        self.last_visible_sent = Some(true);
        self.last_pace_hz_sent = Some(initial_pace_hz);
        self.closing = false;
        self.kept_dirty = false;
        self.last_screen_gen = u64::MAX;
        self.last_screen_id = u64::MAX;
        self.cell_size_dirty = false;
        self.pending_font_size_resize = false;
        self.last_sent_cells = if already_sized_owner {
            initial_dims
        } else {
            (0, 0)
        };
        self.pointer_capture = PointerCapture::None;
        self.last_mouse_cell = None;
        self.clear_pending_latencies();
        self.clear_selection();
        let trigger = if self.focused {
            AttachResizeTrigger::ExplicitFocus
        } else {
            AttachResizeTrigger::PassiveConfigure
        };
        self.send_size(trigger);
    }

    /// Detaches (if attached) and waits, keeping the last screen and saying `why`.
    pub fn wait(&mut self, why: &str) {
        if matches!(&self.backend, TerminalBackend::Waiting { why: w } if w == why) {
            return;
        }
        log::info!("glyph-host: terminal {:?} waits: {why}", self.id);
        self.backend = TerminalBackend::Waiting {
            why: why.to_owned(),
        };
        self.last_visible_sent = None;
        self.last_pace_hz_sent = None;
        self.closing = false;
        self.cell_size_dirty = false;
        self.pending_font_size_resize = false;
        self.label_kept_screen(why);
        self.pointer_capture = PointerCapture::None;
        self.last_mouse_cell = None;
        self.displayed_scrollback_offset = 0;
        self.pending_scrollback_shift = false;
        self.last_alt_screen = false;
        self.clear_pending_latencies();
    }

    /// Termd was asked to kill this terminal (`true`): the last screen stays and says so. It
    /// refused (`false`): the window is as it was.
    pub fn set_closing(&mut self, closing: bool) {
        self.closing = closing;
        match &self.backend {
            _ if closing => {
                self.label_kept_screen("Closing.");
            }
            TerminalBackend::Waiting { why } => self.label_kept_screen(&why.clone()),
            TerminalBackend::Live(_) => {
                self.last_screen_gen = u64::MAX;
                self.last_screen_id = u64::MAX;
            }
            #[cfg(test)]
            TerminalBackend::Mock { .. } => {}
        }
    }

    /// Apply live terminal behavior settings (`terminal.*` from `StageLiveConfig`).
    ///
    /// When this terminal has no explicit per-pane font-size override (`font_size_override == None`),
    /// changing `config.cell_height` derives integer-snapped `(cell_w, cell_h)` together from
    /// `font_aspect`, marks `constraints_dirty` so `WmState` receives updated `SizeConstraints`,
    /// and reflows `desired_cells` into the fixed window frame immediately.
    pub fn set_config(&mut self, config: TerminalConfig) {
        let height_changed = (config.cell_height - self.config.cell_height).abs() > 1e-3
            && config.cell_height.is_finite()
            && config.cell_height >= MIN_TERMINAL_CELL_HEIGHT;
        self.config = config;
        if height_changed && self.font_size_override.is_none() {
            let _ = self.apply_effective_cell_size(true);
        }
    }

    /// Update `config`, `cell_size`, and `SizeConstraints` WITHOUT sending a PTY resize yet.
    /// Pair with [`Self::flush_deferred_config_resize`] after `drain_wm_effects()` so editing both
    /// layout (`wm`/`dock`/`titlebar_height`) and `terminal.cell_height` together sends 1 resize.
    pub fn set_config_deferred_resize(&mut self, config: TerminalConfig) -> bool {
        let height_changed = (config.cell_height - self.config.cell_height).abs() > 1e-3
            && config.cell_height.is_finite()
            && config.cell_height >= MIN_TERMINAL_CELL_HEIGHT;
        self.config = config;
        if height_changed && self.font_size_override.is_none() {
            return self.apply_effective_cell_size(false);
        }
        false
    }

    /// Flush a synchronously deferred font-size resize after `drain_wm_effects()` for any terminal
    /// that did not already receive a `Configure` matching the new `cell_size`.
    pub fn flush_deferred_config_resize(&mut self) {
        if std::mem::take(&mut self.pending_font_size_resize) {
            if let Some((w, h)) = self.last_configure_size {
                self.desired_cells = configure_to_cells(w, h, self.cell_size);
                self.send_size(self.font_size_resize_trigger());
            }
        }
    }

    /// Update the live monospace font aspect (`StageFontMetrics::aspect`) so zoomed cell widths
    /// stay aspect-true for the active font family.
    pub fn set_font_aspect(&mut self, aspect: f32) -> bool {
        self.set_font_aspect_inner(aspect, true)
    }

    /// Like [`Self::set_font_aspect`], without sending a PTY resize yet (paired with
    /// [`Self::flush_deferred_config_resize`]).
    pub fn set_font_aspect_deferred_resize(&mut self, aspect: f32) -> bool {
        self.set_font_aspect_inner(aspect, false)
    }

    fn set_font_aspect_inner(&mut self, aspect: f32, send_immediately: bool) -> bool {
        if !aspect.is_finite() || aspect <= 0.2 || aspect > 1.2 {
            return false;
        }
        if (aspect - self.font_aspect).abs() <= 1e-4 {
            return false;
        }
        self.font_aspect = aspect;
        self.apply_effective_cell_size(send_immediately)
    }

    fn default_font_px(&self) -> f32 {
        if self.config.cell_height.is_finite() {
            self.config
                .cell_height
                .clamp(MIN_TERMINAL_CELL_HEIGHT, MAX_TERMINAL_CELL_HEIGHT)
                .round()
        } else {
            DEFAULT_CELL_SIZE.1
        }
    }

    /// Trigger used when a font-size change resizes this terminal: focused `Role::Attach`
    /// terminals take durable ownership (`ExplicitFocus`, `if_vacant: false`, except isolated
    /// foreign namespaces which stay vacant-only) so user font-size changes always take effect on
    /// the focused pane; unfocused terminals keep `PassiveConfigure` (`if_vacant: true`) so
    /// background Settings edits never steal ownership from another viewer.
    fn font_size_resize_trigger(&self) -> AttachResizeTrigger {
        if self.focused {
            AttachResizeTrigger::ExplicitFocus
        } else {
            AttachResizeTrigger::PassiveConfigure
        }
    }

    /// Current effective terminal font size (cell height in logical px): per-pane override when
    /// set, else `config.cell_height`.
    #[must_use]
    pub fn effective_font_px(&self) -> f32 {
        let raw = self.font_size_override.unwrap_or(self.config.cell_height);
        if raw.is_finite() {
            raw.clamp(MIN_TERMINAL_CELL_HEIGHT, MAX_TERMINAL_CELL_HEIGHT)
                .round()
        } else {
            DEFAULT_CELL_SIZE.1
        }
    }

    /// Per-pane saved font size override (logical px), or `None` when following Settings default.
    #[must_use]
    pub const fn font_size_override(&self) -> Option<f32> {
        self.font_size_override
    }

    /// Current desired `(cols, rows)` computed for the window's configured content area.
    #[must_use]
    pub const fn desired_cells(&self) -> (u16, u16) {
        self.desired_cells
    }

    /// Set (or clear with `None`) this terminal's per-pane font size override immediately.
    ///
    /// If `override_px` equals the current global default (`self.config.cell_height`), the
    /// per-pane override is cleared back to `None` so subsequent Settings `terminal.cell_height`
    /// changes continue resizing this terminal.
    pub fn set_font_size_override(&mut self, override_px: Option<f32>) -> bool {
        self.set_font_size_override_inner(override_px, true)
    }

    pub(crate) fn set_font_size_override_inner(
        &mut self,
        override_px: Option<f32>,
        send_immediately: bool,
    ) -> bool {
        let default_px = self.default_font_px();
        let normalized = override_px
            .filter(|v| v.is_finite())
            .map(|v| {
                v.clamp(MIN_TERMINAL_CELL_HEIGHT, MAX_TERMINAL_CELL_HEIGHT)
                    .round()
            })
            .filter(|&v| (v - default_px).abs() >= 0.01);
        let override_changed = match (self.font_size_override, normalized) {
            (Some(a), Some(b)) => (a - b).abs() > 1e-3,
            (None, None) => false,
            _ => true,
        };
        self.font_size_override = normalized;
        let cell_changed = self.apply_effective_cell_size(send_immediately);
        override_changed || cell_changed
    }

    /// Step this terminal's font size by `delta_px` (e.g. `+2.0` / `-2.0`) immediately with zero
    /// debounce timer. Stepping back onto `self.config.cell_height` clears `font_size_override`
    /// to `None`.
    #[cfg(test)]
    pub fn step_font_size(&mut self, delta_px: f32) -> (bool, f32) {
        self.step_font_size_detailed(delta_px, true)
    }

    pub(crate) fn step_font_size_detailed(
        &mut self,
        delta_px: f32,
        send_immediately: bool,
    ) -> (bool, f32) {
        let cur = self.effective_font_px();
        let next = (cur + delta_px)
            .clamp(MIN_TERMINAL_CELL_HEIGHT, MAX_TERMINAL_CELL_HEIGHT)
            .round();
        let changed = self.set_font_size_override_inner(Some(next), send_immediately);
        (changed, self.effective_font_px())
    }

    /// Clear any per-pane font-size override so this terminal tracks `config.cell_height` again
    /// immediately.
    #[cfg(test)]
    pub fn reset_font_size(&mut self) -> (bool, f32) {
        self.reset_font_size_detailed(true)
    }

    pub(crate) fn reset_font_size_detailed(&mut self, send_immediately: bool) -> (bool, f32) {
        let changed = self.set_font_size_override_inner(None, send_immediately);
        (changed, self.effective_font_px())
    }

    fn apply_effective_cell_size(&mut self, send_immediately: bool) -> bool {
        let next_cell = derive_terminal_cell_size(self.effective_font_px(), self.font_aspect);
        let changed = (next_cell.0 - self.cell_size.0).abs() > 1e-3
            || (next_cell.1 - self.cell_size.1).abs() > 1e-3;
        if !changed {
            return false;
        }
        self.cell_size = next_cell;
        self.meta.constraints = terminal_constraints(self.cell_size);
        self.constraints_dirty = true;
        self.cell_size_dirty = true;
        self.kept_dirty = true;
        if let Some((w, h)) = self.last_configure_size {
            self.desired_cells = configure_to_cells(w, h, self.cell_size);
        }
        if let Some(opts) = self.unborn.as_deref_mut() {
            opts.cols = self.desired_cells.0;
            opts.rows = self.desired_cells.1;
        }
        if self.last_configure_size.is_some() {
            if send_immediately {
                self.pending_font_size_resize = false;
                self.send_size(self.font_size_resize_trigger());
            } else {
                self.pending_font_size_resize = true;
            }
        }
        true
    }

    fn apply_displayed_screen(
        &mut self,
        arc: Arc<Screen>,
        gen: u64,
        scrollback_offset: u64,
        alt_screen: bool,
        fill_delta: Option<term_session::ScreenFillDelta>,
    ) {
        self.last_screen_gen = gen;
        self.last_screen_id = arc.screen_id;
        let dims_changed =
            arc.cols != self.cached_screen.cols || arc.rows != self.cached_screen.rows;
        if alt_screen != self.last_alt_screen {
            self.last_alt_screen = alt_screen;
            if self.selection.clear() {
                self.selection_dirty = true;
            }
        }
        self.cached_screen = Arc::clone(&arc);
        self.kept_base = arc;
        if dims_changed {
            self.displayed_scrollback_offset = scrollback_offset;
            self.pending_scrollback_shift = false;
            if self.selection.clear() {
                self.selection_dirty = true;
            }
        } else if sync_selection_after_screen_poll(
            &mut self.selection,
            &self.cached_screen,
            &mut self.displayed_scrollback_offset,
            &mut self.pending_scrollback_shift,
            scrollback_offset,
            fill_delta.as_ref(),
        ) {
            self.selection_dirty = true;
        }
    }

    /// Current committed pixel size of the displayed screen at `cell_size`.
    #[must_use]
    pub fn displayed_pixel_size(&self) -> (f32, f32) {
        (
            f32::from(self.cached_screen.cols) * self.cell_size.0,
            f32::from(self.cached_screen.rows) * self.cell_size.1,
        )
    }

    #[cfg(test)]
    pub fn set_mock_reconnecting_for_test(&mut self, reconnecting: bool) {
        if let TerminalBackend::Mock {
            reconnecting: flag, ..
        } = &mut self.backend
        {
            *flag = reconnecting;
        }
    }

    #[cfg(test)]
    pub fn push_mock_screen_for_test(&mut self, screen: Screen) {
        if let TerminalBackend::Mock {
            pending_screens, ..
        } = &mut self.backend
        {
            pending_screens.push_back(screen);
        }
    }

    #[cfg(test)]
    #[must_use]
    pub(crate) fn mock_for_stage_test(
        surface_id: SurfaceId,
        target: Target,
        id: String,
        role: Role,
        cols: u16,
        rows: u16,
        cell_size: (f32, f32),
    ) -> Self {
        let mut term = Self::waiting(surface_id, target, id, None, "mock", cell_size);
        let scr = Arc::new(Screen::new(cols, rows));
        term.cached_screen = Arc::clone(&scr);
        term.kept_base = scr;
        term.desired_cells = (cols, rows);
        term.last_sent_cells = (cols, rows);
        term.backend = TerminalBackend::Mock {
            handle: 7,
            role,
            reconnecting: false,
            modes: term_cells::Modes::default(),
            sent: Vec::new(),
            pending_refusal: false,
            pending_screens: std::collections::VecDeque::new(),
        };
        term.last_visible_sent = Some(true);
        term.last_pace_hz_sent = Some(term_session::DEFAULT_PACE_HZ);
        term
    }

    #[cfg(test)]
    pub(crate) fn take_mock_sent_for_test(&mut self) -> Vec<MockSent> {
        let TerminalBackend::Mock { sent, .. } = &mut self.backend else {
            return Vec::new();
        };
        std::mem::take(sent)
    }

    #[cfg(test)]
    pub(crate) fn take_mock_resizes_for_test(&mut self) -> Vec<(u16, u16, Option<TakeOptions>)> {
        let TerminalBackend::Mock { sent, .. } = &mut self.backend else {
            return Vec::new();
        };
        std::mem::take(sent)
            .into_iter()
            .filter_map(|ev| match ev {
                MockSent::Resize(c, r) => Some((c, r, None)),
                MockSent::TakeAndResize(c, r, opts) => Some((c, r, Some(opts))),
                _ => None,
            })
            .collect()
    }

    /// Set the effective `option_as_alt` mode applied to the next dispatched key event.
    pub fn set_active_option_as_alt(&mut self, mode: OptionAsAlt) {
        self.active_option_as_alt = mode;
    }

    /// Current non-empty visible selection bounds in cell coordinates (`None` when empty).
    #[must_use]
    pub fn selection_bounds(&self) -> Option<SelectionBounds> {
        self.selection.bounds()
    }

    /// True when this terminal currently has a non-empty text selection.
    #[must_use]
    pub fn has_selection(&self) -> bool {
        !self.selection.is_empty()
    }

    /// Clear any active text selection. Returns `true` when a visible selection was cleared.
    pub fn clear_selection(&mut self) -> bool {
        if self.selection.clear() {
            self.selection_dirty = true;
            true
        } else {
            false
        }
    }

    /// Copy the active selection text and automatically clear the selection highlight.
    /// Returns `None` when no text is selected.
    pub fn copy_and_clear_selection(&mut self) -> Option<String> {
        if !self.has_selection() {
            return None;
        }
        let text = self.selection.text(&self.cached_screen);
        self.clear_selection();
        (!text.is_empty()).then_some(text)
    }

    /// Drain whether the visual selection changed since the last render / check.
    pub fn take_selection_dirty(&mut self) -> bool {
        std::mem::take(&mut self.selection_dirty)
    }

    /// Drain any finalized selection text queued by `terminal.copy_on_select`.
    pub fn take_copy_on_select(&mut self) -> Option<String> {
        self.pending_copy_on_select.take()
    }

    /// Drain whether a middle-click requested a Linux `PRIMARY` paste into this terminal.
    pub fn take_middle_paste_request(&mut self) -> bool {
        std::mem::take(&mut self.pending_middle_paste)
    }

    /// Drain any `OSC 52` clipboard writes accepted while `terminal.osc52_clipboard` is enabled.
    pub fn take_clipboard_writes(&mut self) -> Vec<ClipboardWrite> {
        std::mem::take(&mut self.pending_clipboard_writes)
    }

    #[cfg(test)]
    pub(crate) fn push_clipboard_write_for_test(&mut self, write: ClipboardWrite) {
        if self.config.osc52_clipboard {
            self.pending_clipboard_writes.push(write);
        }
    }

    #[cfg(test)]
    pub(crate) fn push_meta_update_for_test(
        &mut self,
        title: Option<String>,
        urgent: Option<bool>,
    ) {
        self.pending_test_meta = Some((title, urgent));
    }

    /// Whether hovering this terminal should display an I-beam text cursor (`CursorIcon::Text`):
    /// true when the terminal handles clicks as text selection (no TUI mouse tracking, `Shift`
    /// bypass held, or currently dragging a selection).
    #[must_use]
    pub fn wants_text_cursor(&self, mods: Modifiers) -> bool {
        if matches!(
            self.pointer_capture,
            PointerCapture::SelectionArmed { .. } | PointerCapture::Selecting
        ) {
            return true;
        }
        self.backend_modes().mouse == MouseTracking::Off || mods.shift
    }

    fn backend_modes(&self) -> term_cells::Modes {
        match &self.backend {
            TerminalBackend::Live(session) => session.modes(),
            TerminalBackend::Waiting { .. } => term_cells::Modes::default(),
            #[cfg(test)]
            TerminalBackend::Mock { modes, .. } => *modes,
        }
    }

    fn backend_handle(&self) -> Option<u32> {
        match &self.backend {
            TerminalBackend::Live(session) => Some(session.handle()),
            TerminalBackend::Waiting { .. } => None,
            #[cfg(test)]
            TerminalBackend::Mock { handle, .. } => Some(*handle),
        }
    }

    fn stamp_pending_key(&mut self, now: Instant) {
        let max_age = if self.pending_key_echoed {
            MAX_PENDING_LATENCY_AGE
        } else {
            MAX_UNANSWERED_KEY_AGE
        };
        let replace = self
            .pending_key_at
            .is_none_or(|prev| now.saturating_duration_since(prev) > max_age);
        if replace {
            self.pending_key_at = Some(now);
            self.pending_key_echoed = false;
        }
    }

    fn note_fresh_cells_at(&mut self, now: Instant) {
        let replace_cells = self
            .pending_cells_at
            .is_none_or(|prev| now.saturating_duration_since(prev) > MAX_PENDING_LATENCY_AGE);
        if replace_cells {
            self.pending_cells_at = Some(now);
        }
        if let Some(key_at) = self.pending_key_at {
            let max_age = if self.pending_key_echoed {
                MAX_PENDING_LATENCY_AGE
            } else {
                MAX_UNANSWERED_KEY_AGE
            };
            if now.saturating_duration_since(key_at) <= max_age {
                self.pending_key_echoed = true;
            } else {
                self.pending_key_at = None;
                self.pending_key_echoed = false;
            }
        }
    }

    /// Clear any pending key/cells latency timestamps (called on disconnect, capture, or when a
    /// commit lands on or transitions onto a hidden or non-renderable output).
    pub fn clear_pending_latencies(&mut self) {
        self.pending_key_at = None;
        self.pending_key_echoed = false;
        self.pending_cells_at = None;
    }

    /// Consume and return `(key_to_present_ms, cells_to_present_ms)` as of `now` (immediately
    /// after `gpu.queue.present()`).
    ///
    /// - `cells_to_present_ms` measures from the first unpresented fresh `CELLS` commit to `now`
    ///   (dropped if older than [`MAX_PENDING_LATENCY_AGE`]).
    /// - `key_to_present_ms` is recorded ONLY when a fresh `CELLS` commit arrived after the
    ///   earliest unanswered key within [`MAX_UNANSWERED_KEY_AGE`] (`pending_key_echoed == true`)
    ///   and presented within [`MAX_PENDING_LATENCY_AGE`], preventing silent keys or unrelated
    ///   redraws from polluting the ring while still capturing long Stage render stalls.
    pub fn take_presented_latencies(&mut self, now: Instant) -> (Option<f64>, Option<f64>) {
        let cells_ms = self
            .pending_cells_at
            .take()
            .filter(|&at| now.saturating_duration_since(at) <= MAX_PENDING_LATENCY_AGE)
            .map(|at| now.saturating_duration_since(at).as_secs_f64() * 1000.0);
        let key_ms = if self.pending_key_echoed {
            self.pending_key_echoed = false;
            self.pending_key_at
                .take()
                .filter(|&at| now.saturating_duration_since(at) <= MAX_PENDING_LATENCY_AGE)
                .map(|at| now.saturating_duration_since(at).as_secs_f64() * 1000.0)
        } else {
            if self
                .pending_key_at
                .is_some_and(|at| now.saturating_duration_since(at) > MAX_UNANSWERED_KEY_AGE)
            {
                self.pending_key_at = None;
            }
            None
        };
        (key_ms, cells_ms)
    }

    fn send_wire_key(&mut self, wire_key: Key, now: Instant) {
        let stamp =
            wire_key.action != Some(KeyAction::Release) && !is_modifier_key_name(&wire_key.key);
        let sent = match &mut self.backend {
            TerminalBackend::Live(session) => {
                session.send_key(wire_key);
                true
            }
            TerminalBackend::Waiting { .. } => false,
            #[cfg(test)]
            TerminalBackend::Mock { sent, .. } => {
                sent.push(MockSent::Key(wire_key));
                true
            }
        };
        if sent && stamp {
            self.stamp_pending_key(now);
        }
    }

    fn send_wire_input(&mut self, bytes: Vec<u8>, now: Instant) {
        let stamp = !bytes.is_empty();
        let sent = match &mut self.backend {
            TerminalBackend::Live(session) => {
                session.send_input(bytes);
                true
            }
            TerminalBackend::Waiting { .. } => false,
            #[cfg(test)]
            TerminalBackend::Mock { sent, .. } => {
                sent.push(MockSent::Input(bytes));
                true
            }
        };
        if sent && stamp {
            self.stamp_pending_key(now);
        }
    }

    fn send_wire_paste(&mut self, text: String, now: Instant) {
        let stamp = !text.is_empty();
        let sent = match &mut self.backend {
            TerminalBackend::Live(session) => {
                session.send_paste(text);
                true
            }
            TerminalBackend::Waiting { .. } => false,
            #[cfg(test)]
            TerminalBackend::Mock { sent, .. } => {
                sent.push(MockSent::Paste(text));
                true
            }
        };
        if sent && stamp {
            self.stamp_pending_key(now);
        }
    }

    fn send_wire_mouse(&mut self, mouse: Mouse) {
        match &mut self.backend {
            TerminalBackend::Live(session) => session.send_mouse(mouse),
            TerminalBackend::Waiting { .. } => {}
            #[cfg(test)]
            TerminalBackend::Mock { sent, .. } => sent.push(MockSent::Mouse(mouse)),
        }
    }

    fn send_wire_view(&mut self, view: View) {
        match &mut self.backend {
            TerminalBackend::Live(session) => session.send_view(view),
            TerminalBackend::Waiting { .. } => {}
            #[cfg(test)]
            TerminalBackend::Mock { sent, .. } => sent.push(MockSent::View(view)),
        }
    }

    fn label_kept_screen(&mut self, why: &str) {
        self.cached_screen = Arc::new(with_status_line(&self.kept_base, why));
        self.kept_dirty = true;
    }

    /// Logical cell pitch `(cw, ch)` for rendering, pointer/link hit-testing, `desired_cells`,
    /// `SizeConstraints`, and outgoing PTY resizes.
    #[must_use]
    pub fn cell_size(&self) -> (f32, f32) {
        self.cell_size
    }

    #[must_use]
    pub fn is_live(&self) -> bool {
        matches!(self.backend, TerminalBackend::Live(_))
    }

    /// Whether this provider currently has a session backend that accepts visibility (`Op::Suspend`)
    /// and pace (`Op::SetPace`) synchronization.
    #[must_use]
    pub(crate) fn accepts_session_sync(&self) -> bool {
        !matches!(self.backend, TerminalBackend::Waiting { .. })
    }

    /// Last visibility state dispatched to the current session backend (`None` while waiting).
    #[must_use]
    pub(crate) const fn last_visible_sent(&self) -> Option<bool> {
        self.last_visible_sent
    }

    /// Last `pace_hz` known to be active on the current session backend (`None` while waiting).
    #[must_use]
    pub(crate) const fn last_pace_hz_sent(&self) -> Option<u16> {
        self.last_pace_hz_sent
    }

    /// Update the daemon's token-bucket cell pacing rate (`Op::SetPace`, clamped `1..=1000` Hz)
    /// for this terminal's owning output refresh rate.
    pub fn set_pace_hz(&mut self, hz: u16) {
        let hz = hz.clamp(term_session::MIN_PACE_HZ, term_session::MAX_PACE_HZ);
        match &mut self.backend {
            TerminalBackend::Live(session) => {
                self.last_pace_hz_sent = Some(hz);
                session.set_pace_hz(hz);
            }
            TerminalBackend::Waiting { .. } => {}
            #[cfg(test)]
            TerminalBackend::Mock { sent, .. } => {
                self.last_pace_hz_sent = Some(hz);
                sent.push(MockSent::SetPace(hz));
            }
        }
    }

    /// Live throughput/pacing counters of the underlying session, when attached.
    #[must_use]
    pub fn session_stats(&self) -> Option<term_session::SessionStats> {
        match &self.backend {
            TerminalBackend::Live(session) => Some(session.stats()),
            TerminalBackend::Waiting { .. } => None,
            #[cfg(test)]
            TerminalBackend::Mock { .. } => None,
        }
    }

    /// Send raw input bytes through the underlying live session (used by tests to insert
    /// deterministic ordering markers on the session's async write queue).
    #[cfg(test)]
    pub fn send_input_for_test(&self, bytes: Vec<u8>) {
        if let TerminalBackend::Live(session) = &self.backend {
            session.send_input(bytes);
        }
    }

    /// The daemon subscription handle of the underlying live session, when attached.
    #[cfg(test)]
    #[must_use]
    pub fn live_handle_for_test(&self) -> Option<u32> {
        match &self.backend {
            TerminalBackend::Live(session) => Some(session.handle()),
            TerminalBackend::Waiting { .. } | TerminalBackend::Mock { .. } => None,
        }
    }

    /// Why it is waiting, while it is.
    #[must_use]
    pub fn waiting_why(&self) -> Option<&str> {
        match &self.backend {
            TerminalBackend::Waiting { why } => Some(why),
            TerminalBackend::Live(_) => None,
            #[cfg(test)]
            TerminalBackend::Mock { .. } => None,
        }
    }

    /// The namespace this terminal lives in.
    #[must_use]
    pub fn target(&self) -> &Target {
        &self.target
    }

    /// Mark whether this terminal belongs to this Stage's own locked home namespace (`true`) or
    /// a foreign/remote namespace (`false`).
    pub fn set_home_namespace(&mut self, home: bool) {
        self.home_namespace = home;
    }

    /// Whether this terminal belongs to this Stage's own home namespace.
    #[cfg(test)]
    #[must_use]
    pub const fn is_home_namespace(&self) -> bool {
        self.home_namespace
    }

    /// Mark whether this Stage runs with `--stage-isolated`.
    pub fn set_isolated(&mut self, isolated: bool) {
        self.isolated = isolated;
    }

    /// Whether this terminal runs inside an `--stage-isolated` Stage.
    #[cfg(test)]
    #[must_use]
    pub const fn is_isolated(&self) -> bool {
        self.isolated
    }

    /// The terminal's id in its namespace.
    #[must_use]
    pub fn id(&self) -> &str {
        &self.id
    }

    /// The terminal's id when it lives in this host's namespace (`None` for remote terminals:
    /// their ids name another host's terminals, so they neither restore nor badge local agents).
    #[must_use]
    pub fn termd_id(&self) -> Option<&str> {
        (!self.is_remote()).then_some(self.id.as_str())
    }

    /// Current working directory reported by a live terminal (via OSC 7 / shell integration),
    /// for both local and remote sessions (used for relative file-link resolution).
    #[must_use]
    pub fn raw_pwd(&self) -> Option<&str> {
        match &self.backend {
            TerminalBackend::Live(session) => {
                session.pwd().map(str::trim).filter(|dir| !dir.is_empty())
            }
            TerminalBackend::Waiting { .. } => None,
            #[cfg(test)]
            TerminalBackend::Mock { .. } => None,
        }
    }

    /// Current working directory reported by a live local terminal (via OSC 7 / shell
    /// integration), if non-empty.
    #[must_use]
    pub fn pwd(&self) -> Option<&str> {
        (!self.is_remote()).then(|| self.raw_pwd()).flatten()
    }

    /// Whether this terminal lives on another host (through the bus's `stream.sock`).
    #[must_use]
    pub fn is_remote(&self) -> bool {
        self.target.bus_stream_target().is_some()
    }

    /// Origin tag (`Local` or `Remote { host }`) derived from `self.target()`.
    #[must_use]
    pub fn link_origin(&self) -> LinkOrigin {
        match self.target.bus_stream_target() {
            Some((_, host, _)) => LinkOrigin::Remote {
                host: host.to_owned(),
            },
            None => LinkOrigin::Local,
        }
    }

    /// Resolve any clickable `OSC 8` hyperlink or plain-text URL / file reference under
    /// content-local pixel coordinates `(x, y)`.
    #[must_use]
    pub fn link_at_px(
        &self,
        x: f32,
        y: f32,
        fallback_cwd: Option<&str>,
        local_host: Option<&str>,
    ) -> Option<ResolvedTerminalLink> {
        if !x.is_finite() || !y.is_finite() || x < 0.0 || y < 0.0 {
            return None;
        }
        let col = (x / self.cell_size.0.max(1.0)).floor() as i64;
        let row = (y / self.cell_size.1.max(1.0)).floor() as i64;
        let screen = self.cached_screen.as_ref();
        if col < 0 || row < 0 || col >= i64::from(screen.cols) || row >= i64::from(screen.rows) {
            return None;
        }
        let cwd = self.raw_pwd().or(fallback_cwd);
        let eff_local = local_host.or(local_machine_hostname());
        resolve_screen_link_at_cell(
            screen,
            col as u16,
            row as u16,
            cwd,
            self.link_origin(),
            eff_local,
        )
    }

    /// Sends the window's size to termd using durable ownership only (zero transient leases):
    /// - `Role::Watch`: read-only, never resizes.
    /// - `Role::Own`: always resizes directly on every size change (focused or unfocused).
    /// - `Role::Attach`:
    ///   - `PassiveConfigure` (focused or unfocused): attempts vacant-only durable `take`
    ///     (`if_vacant: true, transient: false, size: Some((cols, rows))`).
    ///   - `ExplicitFocus`: attempts durable `take` (`TakeOptions::default()`), except isolated
    ///     foreign-namespace terminals which stay strictly vacant-only durable.
    fn send_size(&mut self, trigger: AttachResizeTrigger) {
        let (cols, rows) = self.desired_cells;
        match &mut self.backend {
            TerminalBackend::Live(session) => match session.role() {
                Role::Watch => {}
                Role::Own => {
                    if (cols, rows) == self.last_sent_cells {
                        return;
                    }
                    session.send_resize(cols, rows);
                    self.last_sent_cells = (cols, rows);
                }
                Role::Attach => {
                    if trigger == AttachResizeTrigger::ExplicitFocus {
                        self.last_sent_cells = (0, 0);
                    }
                    if (cols, rows) == self.last_sent_cells {
                        return;
                    }
                    let opts = attach_take_options(
                        self.home_namespace,
                        self.isolated,
                        trigger,
                        cols,
                        rows,
                    );
                    session.send_take_and_resize_with(cols, rows, opts);
                    self.last_sent_cells = (cols, rows);
                }
            },
            TerminalBackend::Waiting { .. } => {}
            #[cfg(test)]
            TerminalBackend::Mock { role, sent, .. } => match *role {
                Role::Watch => {}
                Role::Own => {
                    if (cols, rows) == self.last_sent_cells {
                        return;
                    }
                    sent.push(MockSent::Resize(cols, rows));
                    self.last_sent_cells = (cols, rows);
                }
                Role::Attach => {
                    if trigger == AttachResizeTrigger::ExplicitFocus {
                        self.last_sent_cells = (0, 0);
                    }
                    if (cols, rows) == self.last_sent_cells {
                        return;
                    }
                    let opts = attach_take_options(
                        self.home_namespace,
                        self.isolated,
                        trigger,
                        cols,
                        rows,
                    );
                    sent.push(MockSent::TakeAndResize(cols, rows, opts));
                    self.last_sent_cells = (cols, rows);
                }
            },
        }
    }

    fn commit(&mut self, out: &mut Vec<SurfaceMessage>) {
        let committed = self.displayed_pixel_size();
        self.commit_serial += 1;
        self.content_gen += 1;
        out.push(SurfaceMessage::Commit {
            surface: self.surface_id,
            serial: self.commit_serial,
            ack_configure: self.pending_ack.take(),
            committed_size: committed,
            content_gen: self.content_gen,
        });
    }

    fn px_to_frac_cell(&self, x: f32, y: f32) -> (f64, f64) {
        let cw = f64::from(self.cell_size.0.max(1.0));
        let ch = f64::from(self.cell_size.1.max(1.0));
        let fx = if x.is_finite() {
            f64::from(x.max(0.0)) / cw
        } else {
            0.0
        };
        let fy = if y.is_finite() {
            f64::from(y.max(0.0)) / ch
        } else {
            0.0
        };
        (fx, fy)
    }

    fn frac_cell_to_cell(&self, fx: f64, fy: f64) -> (u16, u16) {
        let max_col = self.cached_screen.cols.saturating_sub(1);
        let max_row = self.cached_screen.rows.saturating_sub(1);
        let col = (fx.floor() as u64).min(u64::from(max_col)) as u16;
        let row = (fy.floor() as u64).min(u64::from(max_row)) as u16;
        (col, row)
    }

    fn handle_input(&mut self, event: SurfaceInput) {
        self.handle_input_at(event, Instant::now(), cfg!(target_os = "macos"));
    }

    fn handle_input_at(&mut self, event: SurfaceInput, now: Instant, is_macos: bool) {
        match event {
            SurfaceInput::Key {
                key,
                code,
                text,
                pressed,
                repeat,
                mods,
            } => {
                let Some(handle) = self.backend_handle() else {
                    return;
                };
                let kitty_keyboard = self.backend_modes().kitty_keyboard;
                let legacy_action = macos_legacy_key_action(
                    is_macos,
                    kitty_keyboard,
                    pressed,
                    &key,
                    code.as_deref(),
                    text.as_deref(),
                    mods,
                    self.active_option_as_alt,
                );
                match legacy_action {
                    MacosLegacyKeyAction::Suppress => {}
                    MacosLegacyKeyAction::SendBytes(bytes) => {
                        if pressed
                            && self.config.selection_clear_on_typing
                            && !is_modifier_key_name(&key)
                        {
                            self.clear_selection();
                        }
                        self.send_wire_input(bytes.to_vec(), now);
                    }
                    MacosLegacyKeyAction::Forward => {
                        if pressed
                            && self.config.selection_clear_on_typing
                            && !is_modifier_key_name(&key)
                        {
                            self.clear_selection();
                        }
                        // termd's key op names keys as the web does: `code` is the physical key,
                        // `key` the logical one (kept on release, so Ctrl+<punct> and key-up
                        // events stay exact).
                        let action = if !pressed {
                            KeyAction::Release
                        } else if repeat {
                            KeyAction::Repeat
                        } else {
                            KeyAction::Press
                        };
                        let wire_key = Key {
                            handle,
                            code: wire_key_code(code.as_deref(), &key),
                            key,
                            mods: wire_mod_names(mods),
                            text: if pressed {
                                text.unwrap_or_default()
                            } else {
                                String::new()
                            },
                            action: Some(action),
                            option_as_alt: self.active_option_as_alt,
                        };
                        self.send_wire_key(wire_key, now);
                    }
                }
            }
            SurfaceInput::Paste(text) => {
                if self.backend_handle().is_none() || text.is_empty() {
                    return;
                }
                if self.config.selection_clear_on_typing {
                    self.clear_selection();
                }
                self.send_wire_paste(text, now);
            }
            SurfaceInput::PointerButton {
                button,
                pressed,
                x,
                y,
                mods,
            } => {
                let (fx, fy) = self.px_to_frac_cell(x, y);
                let cell = self.frac_cell_to_cell(fx, fy);
                if pressed {
                    self.handle_pointer_press(button, (x, y), (fx, fy), cell, mods, now);
                } else {
                    self.handle_pointer_release(button, cell, mods);
                }
            }
            SurfaceInput::PointerMotion { x, y, mods } => {
                let (fx, fy) = self.px_to_frac_cell(x, y);
                let cell = self.frac_cell_to_cell(fx, fy);
                self.handle_pointer_motion((x, y), (fx, fy), cell, mods);
            }
            SurfaceInput::PointerLeave => {
                if self.pointer_capture == PointerCapture::Selecting && self.config.copy_on_select {
                    let text = self.selection.text(&self.cached_screen);
                    if !text.is_empty() {
                        self.pending_copy_on_select = Some(text);
                    }
                }
                self.pointer_capture = PointerCapture::None;
                self.last_mouse_cell = None;
                self.scroll_accum = 0.0;
            }
            SurfaceInput::Scroll { dy, x, y, mods, .. } => {
                let Some(handle) = self.backend_handle() else {
                    return;
                };
                if !dy.is_finite() || dy == 0.0 {
                    return;
                }
                if self.scroll_accum != 0.0 && self.scroll_accum.signum() != dy.signum() {
                    self.scroll_accum = 0.0;
                }
                self.scroll_accum += dy;
                let lines = self.scroll_accum.trunc() as i32;
                if lines == 0 {
                    return;
                }
                self.scroll_accum -= lines as f32;
                let modes = self.backend_modes();
                let (fx, fy) = self.px_to_frac_cell(x, y);
                let cell = self.frac_cell_to_cell(fx, fy);
                if modes.alt_screen || modes.mouse != MouseTracking::Off {
                    let button = if lines > 0 {
                        WireMouseButton::WheelUp
                    } else {
                        WireMouseButton::WheelDown
                    };
                    let wire_mods = wire_mod_names(mods);
                    for _ in 0..lines.unsigned_abs().min(32) {
                        self.send_wire_mouse(Mouse {
                            handle,
                            action: MouseAction::Press,
                            button,
                            col: f64::from(cell.0),
                            row: f64::from(cell.1),
                            mods: wire_mods.clone(),
                        });
                    }
                } else {
                    self.send_wire_view(View::Delta(i64::from(lines)));
                }
            }
        }
    }

    fn handle_pointer_press(
        &mut self,
        button: MouseButton,
        px: (f32, f32),
        frac: (f64, f64),
        cell: (u16, u16),
        mods: Modifiers,
        now: Instant,
    ) {
        let mouse_tracking = self.backend_modes().mouse;
        let send_to_tui = mouse_tracking != MouseTracking::Off && !mods.shift;
        if send_to_tui {
            if !self.focused {
                // Click-to-focus on an unfocused MouseTracking TUI must never inject a stray click.
                self.pointer_capture = PointerCapture::SuppressedUnfocused(button);
                if button == MouseButton::Left {
                    self.clear_selection();
                }
                return;
            }
            let Some(handle) = self.backend_handle() else {
                return;
            };
            self.pointer_capture = PointerCapture::Tui(button);
            self.last_mouse_cell = Some(cell);
            if button == MouseButton::Left {
                self.clear_selection();
            }
            self.send_wire_mouse(Mouse {
                handle,
                action: MouseAction::Press,
                button: wire_mouse_button(button),
                col: f64::from(cell.0),
                row: f64::from(cell.1),
                mods: wire_mod_names(mods),
            });
            return;
        }

        match button {
            MouseButton::Middle => {
                if self.backend_handle().is_some() {
                    self.pending_middle_paste = true;
                }
            }
            MouseButton::Left => {
                let same_cell_multiclick = self
                    .last_click_at
                    .is_some_and(|t| now.saturating_duration_since(t) <= MULTI_CLICK_TIMEOUT)
                    && self.last_click_cell == Some(cell);
                let block = mods.alt && mods.super_key;
                if mods.shift && !block && !same_cell_multiclick && !self.selection.is_empty() {
                    if self.selection.extend(&self.cached_screen, frac.0, frac.1) {
                        self.selection_dirty = true;
                    }
                    self.pointer_capture = PointerCapture::Selecting;
                    self.last_click_at = Some(now);
                    self.last_click_cell = Some(cell);
                    self.click_count = 1;
                    return;
                }

                if same_cell_multiclick {
                    self.click_count = if self.click_count >= 3 {
                        1
                    } else {
                        self.click_count + 1
                    };
                } else {
                    self.click_count = 1;
                }
                self.last_click_at = Some(now);
                self.last_click_cell = Some(cell);

                match self.click_count {
                    2 => {
                        self.selection.start(
                            &self.cached_screen,
                            frac.0,
                            frac.1,
                            SelectionMode::Word,
                            false,
                        );
                        self.selection_dirty = true;
                        self.pointer_capture = PointerCapture::Selecting;
                    }
                    3 => {
                        self.selection.start(
                            &self.cached_screen,
                            frac.0,
                            frac.1,
                            SelectionMode::Line,
                            false,
                        );
                        self.selection_dirty = true;
                        self.pointer_capture = PointerCapture::Selecting;
                    }
                    _ => {
                        self.clear_selection();
                        self.pointer_capture = PointerCapture::SelectionArmed {
                            start_px: px,
                            start_frac: frac,
                            block,
                        };
                    }
                }
            }
            MouseButton::Right | MouseButton::Other(_) => {}
        }
    }

    fn handle_pointer_motion(
        &mut self,
        px: (f32, f32),
        frac: (f64, f64),
        cell: (u16, u16),
        mods: Modifiers,
    ) {
        match self.pointer_capture {
            PointerCapture::SuppressedUnfocused(_) => {}
            PointerCapture::SelectionArmed {
                start_px,
                start_frac,
                block,
            } => {
                let dx = px.0 - start_px.0;
                let dy = px.1 - start_px.1;
                if dx.hypot(dy) >= DRAG_SLOP_PX {
                    self.selection.start(
                        &self.cached_screen,
                        start_frac.0,
                        start_frac.1,
                        SelectionMode::Cell,
                        block,
                    );
                    self.selection.extend(&self.cached_screen, frac.0, frac.1);
                    self.selection_dirty = true;
                    self.pointer_capture = PointerCapture::Selecting;
                }
            }
            PointerCapture::Selecting => {
                if self.selection.extend(&self.cached_screen, frac.0, frac.1) {
                    self.selection_dirty = true;
                }
            }
            PointerCapture::Tui(button) => {
                let tracking = self.backend_modes().mouse;
                if !matches!(tracking, MouseTracking::Button | MouseTracking::Any) {
                    return;
                }
                if self.last_mouse_cell == Some(cell) {
                    return;
                }
                let Some(handle) = self.backend_handle() else {
                    return;
                };
                self.last_mouse_cell = Some(cell);
                self.send_wire_mouse(Mouse {
                    handle,
                    action: MouseAction::Move,
                    button: wire_mouse_button(button),
                    col: f64::from(cell.0),
                    row: f64::from(cell.1),
                    mods: wire_mod_names(mods),
                });
            }
            PointerCapture::None => {
                if self.backend_modes().mouse == MouseTracking::Any && !mods.shift {
                    if self.last_mouse_cell == Some(cell) {
                        return;
                    }
                    let Some(handle) = self.backend_handle() else {
                        return;
                    };
                    self.last_mouse_cell = Some(cell);
                    self.send_wire_mouse(Mouse {
                        handle,
                        action: MouseAction::Move,
                        button: WireMouseButton::None,
                        col: f64::from(cell.0),
                        row: f64::from(cell.1),
                        mods: wire_mod_names(mods),
                    });
                }
            }
        }
    }

    fn handle_pointer_release(&mut self, button: MouseButton, cell: (u16, u16), mods: Modifiers) {
        match self.pointer_capture {
            PointerCapture::SuppressedUnfocused(b) if b == button => {
                self.pointer_capture = PointerCapture::None;
            }
            PointerCapture::SelectionArmed { .. } if button == MouseButton::Left => {
                self.pointer_capture = PointerCapture::None;
            }
            PointerCapture::Selecting if button == MouseButton::Left => {
                self.pointer_capture = PointerCapture::None;
                if self.config.copy_on_select {
                    let text = self.selection.text(&self.cached_screen);
                    if !text.is_empty() {
                        self.pending_copy_on_select = Some(text);
                    }
                }
            }
            PointerCapture::Tui(b) if b == button => {
                self.pointer_capture = PointerCapture::None;
                self.last_mouse_cell = Some(cell);
                if !matches!(
                    self.backend_modes().mouse,
                    MouseTracking::Off | MouseTracking::X10
                ) {
                    if let Some(handle) = self.backend_handle() {
                        self.send_wire_mouse(Mouse {
                            handle,
                            action: MouseAction::Release,
                            button: wire_mouse_button(button),
                            col: f64::from(cell.0),
                            row: f64::from(cell.1),
                            mods: wire_mod_names(mods),
                        });
                    }
                }
            }
            _ => {}
        }
    }
}

impl SurfaceProvider for TerminalProvider {
    fn surface_id(&self) -> SurfaceId {
        self.surface_id
    }

    fn meta(&self) -> &SurfaceMeta {
        &self.meta
    }

    fn poll(&mut self, _dt_secs: f32) -> Vec<SurfaceMessage> {
        let mut out = Vec::new();
        if !self.registered_emitted {
            self.registered_emitted = true;
            out.push(SurfaceMessage::Register {
                surface: self.surface_id,
                meta: self.meta.clone(),
            });
        }

        let mut lost: Option<String> = None;
        // A waiting or closing window commits the screen it kept; a live one, each new screen.
        let mut kept = true;
        let mut fresh = false;
        let mut ended = false;
        let mut live_update: Option<LivePollUpdate> = None;
        #[cfg(test)]
        let mut mock_screens: Vec<Screen> = Vec::new();
        match &mut self.backend {
            TerminalBackend::Live(session) => {
                let _ = session.pump();
                while let Some(write) = session.take_clipboard_write() {
                    if self.config.osc52_clipboard {
                        self.pending_clipboard_writes.push(write);
                    }
                }
                let mut had_refusal = false;
                for refusal in session.take_refusals() {
                    had_refusal = true;
                    log::info!(
                        "glyph-host: terminal {:?} resize/take refused ({}): {}",
                        session.id(),
                        refusal.code,
                        refusal.message
                    );
                }
                if had_refusal && session.role() == Role::Attach {
                    // Never poison `last_sent_cells` after a refused vacant-only attempt: a later
                    // size change or explicit focus should retry cleanly.
                    self.last_sent_cells = (0, 0);
                }
                for notice in session.take_notices() {
                    log::debug!("glyph-host: terminal {:?} notice: {notice}", session.id());
                }

                let live_title = session.title();
                if !live_title.trim().is_empty() && live_title != self.program_title {
                    live_title.clone_into(&mut self.program_title);
                }
                let shown = shown_title(&self.label, &self.program_title);
                if shown != self.meta.title {
                    self.meta.title = shown.to_owned();
                    out.push(SurfaceMessage::UpdateMeta {
                        surface: self.surface_id,
                        title: Some(self.meta.title.clone()),
                        urgent: None,
                        constraints: None,
                    });
                }

                // termd closed the terminal: its window goes. The connection ending instead
                // (`Disconnected`: lost, or the namespace left) leaves the window waiting in
                // place, showing the screen it had, until the namespace answers again.
                if session.is_closed() {
                    ended = true;
                } else {
                    match session.conn_state() {
                        PanelConnState::Live { .. } | PanelConnState::Reconnecting => {}
                        PanelConnState::Lost { detail, .. } if !detail.is_empty() => {
                            lost = Some(detail.clone());
                        }
                        PanelConnState::Lost { .. } => {
                            lost = Some("connection to g3d-termd lost".to_owned());
                        }
                        PanelConnState::Ended { .. } => {
                            lost = Some("the namespace left".to_owned());
                        }
                    }
                }

                // The session blanks its screen while it reconnects; the window keeps the last one.
                kept = self.closing || matches!(session.conn_state(), PanelConnState::Reconnecting);
                let fill_delta = session.take_fill_delta();
                let scrollback_offset = session.scrollback().offset;
                let alt_screen = session.modes().alt_screen;
                let gen = session.screen().generation;
                let screen_id = session.screen().screen_id;
                let screen_arc = (gen != self.last_screen_gen || screen_id != self.last_screen_id)
                    .then(|| Arc::clone(session.screen_arc()));
                if !kept && lost.is_none() {
                    live_update = Some(LivePollUpdate {
                        screen_arc,
                        generation: gen,
                        scrollback_offset,
                        alt_screen,
                        fill_delta,
                    });
                }
            }
            TerminalBackend::Waiting { .. } => {}
            #[cfg(test)]
            TerminalBackend::Mock {
                role,
                reconnecting,
                pending_refusal,
                pending_screens,
                ..
            } => {
                kept = self.closing || *reconnecting;
                if std::mem::take(pending_refusal) && *role == Role::Attach {
                    self.last_sent_cells = (0, 0);
                }
                if !kept {
                    mock_screens.extend(pending_screens.drain(..));
                }
            }
        }
        if let Some(LivePollUpdate {
            screen_arc,
            generation: gen,
            scrollback_offset,
            alt_screen,
            fill_delta,
        }) = live_update
        {
            if let Some(arc) = screen_arc {
                self.apply_displayed_screen(arc, gen, scrollback_offset, alt_screen, fill_delta);
                fresh = true;
            } else {
                if alt_screen != self.last_alt_screen {
                    self.last_alt_screen = alt_screen;
                    if self.selection.clear() {
                        self.selection_dirty = true;
                    }
                }
                if sync_selection_after_screen_poll(
                    &mut self.selection,
                    &self.cached_screen,
                    &mut self.displayed_scrollback_offset,
                    &mut self.pending_scrollback_shift,
                    scrollback_offset,
                    fill_delta.as_ref(),
                ) {
                    self.selection_dirty = true;
                }
            }
        }
        #[cfg(test)]
        for scr in mock_screens {
            let gen = scr.generation;
            let alt = scr.modes.alt_screen;
            self.apply_displayed_screen(Arc::new(scr), gen, 0, alt, None);
            fresh = true;
        }
        if fresh && !kept && lost.is_none() {
            self.note_fresh_cells_at(Instant::now());
        }
        // A lost connection shows its kept screen, saying why, on this same tick.
        if let Some(why) = &lost {
            self.wait(why);
        }
        if std::mem::take(&mut self.constraints_dirty) {
            out.push(SurfaceMessage::UpdateMeta {
                surface: self.surface_id,
                title: None,
                urgent: None,
                constraints: Some(self.meta.constraints),
            });
        }
        #[cfg(test)]
        if let Some((title, urgent)) = self.pending_test_meta.take() {
            if let Some(ref t) = title {
                self.meta.title = t.clone();
            }
            out.push(SurfaceMessage::UpdateMeta {
                surface: self.surface_id,
                title,
                urgent,
                constraints: None,
            });
        }
        let cell_dirty = std::mem::take(&mut self.cell_size_dirty);
        let dirty = if kept || lost.is_some() {
            std::mem::take(&mut self.kept_dirty) || cell_dirty
        } else {
            self.kept_dirty = false;
            fresh || cell_dirty
        };
        if dirty || self.pending_ack.is_some() {
            self.commit(&mut out);
        }
        if ended && !self.unregistered {
            self.unregistered = true;
            out.push(SurfaceMessage::Unregister {
                surface: self.surface_id,
            });
        }

        out
    }

    fn handle_message(&mut self, msg: CompositorMessage) {
        match msg {
            CompositorMessage::Configure { configure, .. } => {
                self.last_configure_size = Some((configure.width, configure.height));
                let (cols, rows) =
                    configure_to_cells(configure.width, configure.height, self.cell_size);
                self.pending_ack = Some(configure.serial);
                self.desired_cells = (cols, rows);
                if let Some(opts) = self.unborn.as_deref_mut() {
                    opts.cols = cols;
                    opts.rows = rows;
                }
                let from_font_size = std::mem::take(&mut self.pending_font_size_resize);
                let trigger = if from_font_size {
                    self.font_size_resize_trigger()
                } else {
                    AttachResizeTrigger::PassiveConfigure
                };
                self.send_size(trigger);
            }
            CompositorMessage::Visibility { visible, .. } => match &mut self.backend {
                TerminalBackend::Live(session) => {
                    self.last_visible_sent = Some(visible);
                    session.set_visible(visible);
                }
                TerminalBackend::Waiting { .. } => {}
                #[cfg(test)]
                TerminalBackend::Mock { sent, .. } => {
                    self.last_visible_sent = Some(visible);
                    sent.push(MockSent::Visibility(visible));
                }
            },
            CompositorMessage::Focus { focused, .. } => {
                self.focused = focused;
                if focused {
                    self.send_size(AttachResizeTrigger::ExplicitFocus);
                }
                // Blur leaves durable ownership and PTY size untouched (no transient lease revert).
            }
            CompositorMessage::Input { event, .. } => {
                self.handle_input(event);
            }
            CompositorMessage::CloseRequested { .. } => {
                // Dropping the provider cleanly detaches from `g3d-termd` without killing
                // terminals that other clients may still be using.
                self.unregistered = true;
            }
        }
    }

    fn cell_screen(&self) -> Option<Arc<Screen>> {
        Some(Arc::clone(&self.cached_screen))
    }
}

/// Synchronize an active [`TerminalSelection`] across one `TerminalProvider::poll()` tick.
///
/// `WorkerControl::ViewReply` (which updates `scrollback_offset`) and the matching whole-screen
/// `CELLS FULL`/`REPAINT` (stamped `delta.scrollback_repaint == true`) arrive on separate queues
/// and may publish on different ticks in either order. This state machine keeps selection locked
/// to the actually displayed screen in all three orderings (same-tick, `ViewReply`-first, and
/// `FULL`-first) without falsely clearing or misaligning the selection.
fn sync_selection_after_screen_poll(
    selection: &mut TerminalSelection,
    screen: &Screen,
    displayed_scrollback_offset: &mut u64,
    pending_scrollback_shift: &mut bool,
    scrollback_offset: u64,
    fill_delta: Option<&term_session::ScreenFillDelta>,
) -> bool {
    if fill_delta.is_some_and(|d| d.resized) {
        *displayed_scrollback_offset = scrollback_offset;
        *pending_scrollback_shift = false;
        return selection.clear();
    }

    let scrollback_repaint = fill_delta.is_some_and(|d| d.scrollback_repaint);
    if scrollback_repaint {
        if scrollback_offset != *displayed_scrollback_offset {
            let dirty = selection.shift_for_scrollback(
                *displayed_scrollback_offset,
                scrollback_offset,
                screen.rows,
            );
            *displayed_scrollback_offset = scrollback_offset;
            *pending_scrollback_shift = false;
            return dirty;
        }
        // The scrolled screen frame landed before `ViewReply` updated `scrollback_offset`:
        // hold the selection across this viewport repaint and shift once `ViewReply` arrives.
        *pending_scrollback_shift = true;
        return false;
    }

    if *pending_scrollback_shift && scrollback_offset != *displayed_scrollback_offset {
        let dirty = selection.shift_for_scrollback(
            *displayed_scrollback_offset,
            scrollback_offset,
            screen.rows,
        );
        *displayed_scrollback_offset = scrollback_offset;
        *pending_scrollback_shift = false;
        return dirty;
    }

    // If `ViewReply` landed first (before the scrolled `FULL`/`REPAINT`), wait for the matching
    // `scrollback_repaint` screen update so selection never misaligns against the old screen.
    if scrollback_offset != *displayed_scrollback_offset {
        return false;
    }

    if let Some(delta) = fill_delta {
        return selection.sync_after_fill(screen, delta);
    }
    false
}

/// Pure screen-cell link lookup shared by [`TerminalProvider::link_at_px`] and unit tests.
///
/// Checks `OSC 8` hyperlinks (`Screen::hyperlink_range_at`) first, then falls back to scanning the
/// soft-wrapped [`term_cells::LogicalLine`] with [`glyph_ui::links::link_at_byte`].
/// When `origin` is [`LinkOrigin::Local`] and `resolved.host` matches `local_host` (e.g. from
/// standard shell `OSC 7;file://$HOSTNAME$PWD` or GNU `ls --hyperlink`), `resolved.host` is
/// normalized to `None` while genuinely foreign hosts stay preserved.
#[must_use]
pub fn resolve_screen_link_at_cell(
    screen: &Screen,
    col: u16,
    row: u16,
    cwd: Option<&str>,
    origin: LinkOrigin,
    local_host: Option<&str>,
) -> Option<ResolvedTerminalLink> {
    if col >= screen.cols || row >= screen.rows {
        return None;
    }

    let enrich_file_ref = |kind: &LinkKind, origin: &LinkOrigin| match kind {
        LinkKind::FileRef(target) => {
            let mut resolved = resolve_file_ref(target, cwd);
            match origin {
                LinkOrigin::Local => {
                    if let (Some(h), Some(local)) = (resolved.host.as_deref(), local_host) {
                        if is_same_host(h, local) {
                            resolved.host = None;
                        }
                    }
                }
                LinkOrigin::Remote { host } => {
                    if resolved.host.is_none() {
                        resolved.host = Some(host.clone());
                    }
                }
            }
            Some(resolved)
        }
        _ => None,
    };

    // 1. Explicit OSC 8 hyperlink takes precedence over plain-text scanning.
    if let Some(osc8) = screen.hyperlink_range_at(col, row) {
        if let Some(kind) = classify_uri(osc8.uri) {
            let mut cell_spans = Vec::new();
            for r in osc8.start_row..=osc8.end_row {
                let cs = if r == osc8.start_row {
                    osc8.start_col
                } else {
                    0
                };
                let ce = if r == osc8.end_row {
                    osc8.end_col
                } else {
                    screen.cols
                };
                if ce > cs {
                    cell_spans.push(LogicalCellSpan {
                        row: r,
                        col_start: cs,
                        col_end: ce,
                    });
                }
            }
            if !cell_spans.is_empty() {
                let resolved_file = enrich_file_ref(&kind, &origin);
                return Some(ResolvedTerminalLink {
                    kind,
                    raw: osc8.uri.to_owned(),
                    resolved_file,
                    origin,
                    cell_spans,
                    from_osc8: true,
                });
            }
        }
    }

    // 2. Soft-wrapped plain-text URL or file reference.
    let logical = screen.logical_line_at(row);
    let byte_idx = logical.byte_at_cell(row, col)?;
    let detected = link_at_byte(&logical.text, byte_idx)?;
    let cell_spans = logical.cell_spans_for_bytes(detected.byte_start, detected.byte_end);
    if cell_spans.is_empty() {
        return None;
    }
    let resolved_file = enrich_file_ref(&detected.kind, &origin);
    Some(ResolvedTerminalLink {
        kind: detected.kind,
        raw: detected.raw,
        resolved_file,
        origin,
        cell_spans,
        from_osc8: false,
    })
}

fn write_screen_line(screen: &mut Screen, row: u16, text: &str, fg: u32) {
    if row >= screen.rows {
        return;
    }
    let cols = screen.cols as usize;
    let row_start = usize::from(row) * cols;
    for cell in &mut screen.cells[row_start..row_start + cols] {
        *cell = Cell::BLANK;
    }
    let mut col = 0usize;
    for (cluster, width) in glyph_ui::grapheme_clusters(text) {
        if width == 0 {
            continue;
        }
        if col + width > cols {
            break;
        }
        let mut chars = cluster.chars();
        let Some(first) = chars.next() else {
            continue;
        };
        let content = if chars.next().is_none() {
            first as u32
        } else {
            let idx = u32::try_from(screen.clusters.len()).unwrap_or(u32::MAX);
            screen.clusters.push(cluster.to_owned());
            term_cells::CLUSTER_BASE.saturating_add(idx)
        };
        screen.cells[row_start + col] = Cell {
            content,
            fg,
            bg: 0,
            ul: 0,
            attrs: 0,
            width: width as u8,
            _pad: 0,
        };
        if width == 2 {
            screen.cells[row_start + col + 1] = Cell {
                content: 0,
                fg: 0,
                bg: 0,
                ul: 0,
                attrs: 0,
                width: 0,
                _pad: 0,
            };
        }
        col += width;
    }
    screen.touch_row(row);
}

/// `screen` with [`plain_why`] wrapped onto its bottom rows, dimmed, and the cursor hidden.
fn with_status_line(screen: &Screen, why: &str) -> Screen {
    let mut out = screen.clone();
    out.reset_id();
    let lines = wrap_words(plain_why(why), usize::from(out.cols));
    let first = out.rows.saturating_sub(lines.len() as u16);
    for (row, line) in (first..out.rows).zip(&lines) {
        write_screen_line(&mut out, row, line, rgb(0x88, 0x94, 0xa8));
    }
    out.cursor.visible = false;
    out
}

/// What a waiting window says about `why`: one plain sentence for the reasons people meet, else
/// `why` itself. The full reason goes to the log and to Inspect (`waiting`).
fn plain_why(why: &str) -> &str {
    let w = why.to_ascii_lowercase();
    if w.starts_with("termd restarting") {
        "Reconnecting to the terminal service."
    } else if w.starts_with("termd disconnected") || w.contains("namespace") && w.contains("gone") {
        "Disconnected: the terminal service stopped. Waiting for it to come back."
    } else if ["host_offline", "bus_down", "not_ready", "bus stream"]
        .iter()
        .any(|k| w.contains(k))
    {
        "The host is not reachable. Waiting for it to come back."
    } else if [
        "not running",
        "no such file",
        "connection refused",
        "not found",
    ]
    .iter()
    .any(|k| w.contains(k))
    {
        "The terminal service is not running. Waiting for it to start."
    } else {
        why
    }
}

/// `text` broken at spaces into lines of at most `cols` display columns (a longer word is cut
/// on extended grapheme cluster boundaries).
fn wrap_words(text: &str, cols: usize) -> Vec<String> {
    let cols = cols.max(1);
    let mut lines: Vec<String> = Vec::new();
    let mut line = String::new();
    let mut line_cols = 0usize;
    for word in text.split_whitespace() {
        let word_cols = glyph_ui::display_width(word);
        if line_cols > 0 && line_cols + 1 + word_cols <= cols {
            line.push(' ');
            line.push_str(word);
            line_cols += 1 + word_cols;
            continue;
        }
        if !line.is_empty() {
            lines.push(std::mem::take(&mut line));
            line_cols = 0;
        }
        if word_cols <= cols {
            line.push_str(word);
            line_cols = word_cols;
            continue;
        }
        for (cluster, w) in glyph_ui::grapheme_clusters(word) {
            if !line.is_empty() && line_cols + w > cols {
                lines.push(std::mem::take(&mut line));
                line_cols = 0;
            }
            line.push_str(cluster);
            line_cols += w;
        }
    }
    if !line.is_empty() || lines.is_empty() {
        lines.push(line);
    }
    lines
}

#[cfg(test)]
mod tests {
    use glyph_wm::{ConfigureSerial, WindowConfigure, WindowStateFlags};

    use super::*;

    #[test]
    fn a_waiting_window_says_why_plainly_and_wraps_it_to_its_width() {
        let lost = "termd disconnected (holder_lost): nothing listens any more: the namespace and \
                    its terminals are gone";
        assert_eq!(
            plain_why(lost),
            "Disconnected: the terminal service stopped. Waiting for it to come back."
        );
        assert_eq!(
            plain_why("termd restarting: brain exited"),
            "Reconnecting to the terminal service."
        );
        assert_eq!(
            plain_why("host_offline: peera is away"),
            "The host is not reachable. Waiting for it to come back."
        );
        assert_eq!(
            plain_why("connect /tmp/x/termd-ns.sock: Connection refused (os error 111)"),
            "The terminal service is not running. Waiting for it to start."
        );
        assert_eq!(plain_why("attaching"), "attaching");

        assert_eq!(
            wrap_words("Disconnected: the terminal service stopped.", 20),
            vec!["Disconnected: the", "terminal service", "stopped."]
        );
        assert_eq!(wrap_words("abcdefghij", 4), vec!["abcd", "efgh", "ij"]);
        assert_eq!(wrap_words("", 10), vec![""]);

        // On a narrow window every word is on screen, on the bottom rows.
        let screen = with_status_line(&Screen::new(24, 10), lost);
        let text: Vec<String> = (0..10)
            .map(|r| {
                screen
                    .row(r)
                    .iter()
                    .map(|c| {
                        char::from_u32(c.content)
                            .filter(|&ch| ch != '\0')
                            .unwrap_or(' ')
                    })
                    .collect::<String>()
                    .trim_end()
                    .to_owned()
            })
            .collect();
        assert_eq!(
            text[6..].join(" "),
            "Disconnected: the terminal service stopped. Waiting for it to come back."
        );
        assert!(text[..6].iter().all(String::is_empty));
    }

    #[test]
    fn with_status_line_assigns_fresh_distinct_screen_id_each_call() {
        let base = Screen::new(24, 10);
        let w1 = with_status_line(&base, "why 1");
        let w2 = with_status_line(&base, "why 2");
        assert_ne!(w1.screen_id, 0);
        assert_ne!(w2.screen_id, 0);
        assert_ne!(
            w1.screen_id, base.screen_id,
            "Waiting overlay must not share screen_id with kept_base"
        );
        assert_ne!(
            w2.screen_id, base.screen_id,
            "Waiting overlay must not share screen_id with kept_base"
        );
        assert_ne!(
            w1.screen_id, w2.screen_id,
            "repeated Waiting transitions must get distinct screen_ids"
        );
    }

    #[test]
    fn write_screen_line_and_wrap_words_handle_wide_cjk_emoji_and_combining_clusters() {
        let fg = rgb(0xee, 0xf2, 0xf7);

        // Wide CJK glyphs occupy 2 cells (width=2 lead + width=0 continuation).
        let mut screen = Screen::new(8, 2);
        write_screen_line(&mut screen, 0, "A日本B", fg);
        let row0 = screen.row(0);
        assert_eq!((row0[0].content, row0[0].width), ('A' as u32, 1));
        assert_eq!((row0[1].content, row0[1].width), ('日' as u32, 2));
        assert_eq!((row0[2].content, row0[2].width), (0, 0));
        assert_eq!((row0[3].content, row0[3].width), ('本' as u32, 2));
        assert_eq!((row0[4].content, row0[4].width), (0, 0));
        assert_eq!((row0[5].content, row0[5].width), ('B' as u32, 1));
        assert_eq!(row0[6], Cell::BLANK);

        // A wide character that would straddle the right edge stops cleanly rather than overflowing.
        let mut narrow = Screen::new(4, 1);
        write_screen_line(&mut narrow, 0, "ABC日", fg);
        assert_eq!(narrow.row(0)[2].content, 'C' as u32);
        assert_eq!(narrow.row(0)[3], Cell::BLANK);

        // Multi-scalar clusters (combining mark, skin-tone, ZWJ family, VS16) intern intact into
        // `screen.clusters` with accurate display column widths.
        let mut rich = Screen::new(10, 1);
        write_screen_line(&mut rich, 0, "e\u{0301}👍🏽👨‍👩‍👧❤️", fg);
        let r = rich.row(0);
        assert_eq!(r[0].width, 1);
        assert_eq!(rich.content_str(&r[0]), "e\u{0301}");
        assert_eq!(r[1].width, 2);
        assert_eq!(r[2].width, 0);
        assert_eq!(rich.content_str(&r[1]), "👍🏽");
        assert_eq!(r[3].width, 2);
        assert_eq!(r[4].width, 0);
        assert_eq!(rich.content_str(&r[3]), "👨‍👩‍👧");
        assert_eq!(r[5].width, 2);
        assert_eq!(r[6].width, 0);
        assert_eq!(rich.content_str(&r[5]), "❤️");
        assert_eq!(r[7], Cell::BLANK);

        // `wrap_words` wraps by display columns and never splits grapheme clusters.
        assert_eq!(wrap_words("日本語テスト", 4), vec!["日本", "語テ", "スト"]);
        assert_eq!(wrap_words("👨‍👩‍👧👍🏽❤️", 4), vec!["👨‍👩‍👧👍🏽", "❤️"]);
        assert_eq!(wrap_words("café\u{0301} ok", 7), vec!["café\u{0301} ok"]);
        // Narrow 1-col wrap with wide clusters still terminates cleanly.
        assert_eq!(wrap_words("日本", 1), vec!["日", "本"]);
    }

    #[test]
    fn configure_to_cells_snaps_and_clamps() {
        assert_eq!(configure_to_cells(900.0, 540.0, (9.0, 18.0)), (100, 30));
        assert_eq!(configure_to_cells(905.0, 550.0, (9.0, 18.0)), (100, 30));
        assert_eq!(
            configure_to_cells(50.0, 20.0, (9.0, 18.0)),
            (MIN_COLS, MIN_ROWS)
        );
    }

    #[test]
    fn wire_key_code_prefers_physical_code() {
        assert_eq!(wire_key_code(Some("BracketLeft"), "["), "BracketLeft");
        assert_eq!(wire_key_code(None, "Enter"), "Enter");
        assert_eq!(wire_key_code(Some(""), "Tab"), "Tab");
    }

    #[test]
    fn nested_wayland_terminal_env_sets_wayland_toolkits_and_unsets_outer_displays() {
        let env_no_rt = nested_wayland_terminal_env("glyph-stage-7", None);
        assert_eq!(
            env_no_rt.get("WAYLAND_DISPLAY"),
            Some(&Some("glyph-stage-7".to_owned()))
        );
        assert!(!env_no_rt.contains_key("XDG_RUNTIME_DIR"));
        assert_eq!(
            env_no_rt.get("QT_QPA_PLATFORM"),
            Some(&Some("wayland".to_owned()))
        );
        assert_eq!(
            env_no_rt.get("GDK_BACKEND"),
            Some(&Some("wayland".to_owned()))
        );
        assert_eq!(
            env_no_rt.get("MOZ_ENABLE_WAYLAND"),
            Some(&Some("1".to_owned()))
        );
        assert_eq!(
            env_no_rt.get("SDL_VIDEODRIVER"),
            Some(&Some("wayland".to_owned()))
        );
        assert_eq!(
            env_no_rt.get("WINIT_UNIX_BACKEND"),
            Some(&Some("wayland".to_owned()))
        );
        assert_eq!(
            env_no_rt.get("ELECTRON_OZONE_PLATFORM_HINT"),
            Some(&Some("wayland".to_owned()))
        );
        assert_eq!(
            env_no_rt.get("XDG_SESSION_TYPE"),
            Some(&Some("wayland".to_owned()))
        );
        assert_eq!(env_no_rt.get("NIXOS_OZONE_WL"), Some(&Some("1".to_owned())));
        assert_eq!(env_no_rt.get("DISPLAY"), Some(&None));
        assert_eq!(env_no_rt.get("WAYLAND_SOCKET"), Some(&None));
        assert_eq!(env_no_rt.get("XDG_ACTIVATION_TOKEN"), Some(&None));
        assert_eq!(env_no_rt.get("DESKTOP_STARTUP_ID"), Some(&None));

        let env_with_rt = nested_wayland_terminal_env(
            "glyph-stage-7",
            Some(std::path::Path::new("/run/user/1000")),
        );
        assert_eq!(
            env_with_rt.get("XDG_RUNTIME_DIR"),
            Some(&Some("/run/user/1000".to_owned()))
        );
        assert_eq!(env_with_rt.get("DISPLAY"), Some(&None));
        assert_eq!(env_with_rt.get("WAYLAND_SOCKET"), Some(&None));
    }

    #[test]
    fn wire_mod_names_uses_w3c_casing() {
        let names = wire_mod_names(Modifiers {
            shift: true,
            ctrl: true,
            alt: true,
            super_key: true,
        });
        assert_eq!(names, vec!["Shift", "Control", "Alt", "Meta"]);
    }

    #[test]
    fn select_boot_terminals_respects_saved_state_and_hidden_ptys() {
        let live: Vec<String> = ["t-c", "t-a", "t-b", "t-d"]
            .into_iter()
            .map(str::to_owned)
            .collect();

        // 1. No saved state file -> adopt all live terminals in sorted order, no spawn.
        let plan = select_boot_terminals(&live, None);
        assert_eq!(plan.adopt_ids, vec!["t-a", "t-b", "t-c", "t-d"]);
        assert_eq!(plan.hidden_count, 0);
        assert!(!plan.spawn_initial);

        // 2. No saved state file + empty namespace -> spawn 1 fresh shell.
        let plan = select_boot_terminals(&[], None);
        assert!(plan.adopt_ids.is_empty());
        assert_eq!(plan.hidden_count, 0);
        assert!(plan.spawn_initial);

        // 3. Valid saved state with subset -> adopt ONLY saved IDs, leave others hidden.
        let saved: HashSet<String> = ["t-d", "t-b", "t-dead"]
            .into_iter()
            .map(str::to_owned)
            .collect();
        let plan = select_boot_terminals(&live, Some(&saved));
        assert_eq!(plan.adopt_ids, vec!["t-b", "t-d"]);
        assert_eq!(plan.hidden_count, 2);
        assert!(!plan.spawn_initial);

        // 4. Valid saved state had >=1 terminal, but all saved ones died while hidden ones live
        //    -> never resurrect hidden ones; spawn 1 fresh shell.
        let all_dead: HashSet<String> = ["t-gone-1", "t-gone-2"]
            .into_iter()
            .map(str::to_owned)
            .collect();
        let plan = select_boot_terminals(&live, Some(&all_dead));
        assert!(plan.adopt_ids.is_empty());
        assert_eq!(plan.hidden_count, 4);
        assert!(plan.spawn_initial);

        // 5. Valid saved state had 0 terminals and live hidden PTYs exist -> open cleanly without
        //    resurrecting hidden PTYs or spawning a duplicate.
        let empty_saved = HashSet::new();
        let plan = select_boot_terminals(&live, Some(&empty_saved));
        assert!(plan.adopt_ids.is_empty());
        assert_eq!(plan.hidden_count, 4);
        assert!(!plan.spawn_initial);

        // 6. Valid saved state had 0 terminals and namespace is empty -> spawn 1 fresh shell.
        let plan = select_boot_terminals(&[], Some(&empty_saved));
        assert!(plan.adopt_ids.is_empty());
        assert_eq!(plan.hidden_count, 0);
        assert!(plan.spawn_initial);
    }

    #[test]
    fn spawner_ids_are_unique_and_local_options_carry_the_env() {
        let mut spawner = TerminalSpawner::default();
        let (a, b) = (spawner.next_id(), spawner.next_id());
        assert_ne!(a, b);
        assert!(a.starts_with(&format!("stage-{}-", std::process::id())));
        let bare = spawner.local(a.clone(), Some(vec![]), Some("  ".into()));
        assert!(bare.argv.is_none() && bare.cwd.is_none() && bare.env.is_none());
        spawner.set_env(nested_wayland_terminal_env("glyph-stage-2", None));
        let opts = spawner.local(b, Some(vec!["htop".into()]), Some(" /tmp ".into()));
        assert_eq!(opts.argv, Some(vec!["htop".to_owned()]));
        assert_eq!(opts.cwd.as_deref(), Some("/tmp"));
        let env = opts.env.expect("local env");
        assert_eq!(
            env.get("WAYLAND_DISPLAY"),
            Some(&Some("glyph-stage-2".to_owned()))
        );
        assert_eq!(env.get("DISPLAY"), Some(&None));
        assert!(TerminalSpawner::remote(a, None).env.is_none());
    }

    #[test]
    fn remote_with_cwd_omits_blank_and_tilde_and_keeps_absolute_path() {
        assert_eq!(
            TerminalSpawner::remote_with_cwd("r1".into(), None, None).cwd,
            None
        );
        assert_eq!(
            TerminalSpawner::remote_with_cwd("r2".into(), None, Some(String::new())).cwd,
            None
        );
        assert_eq!(
            TerminalSpawner::remote_with_cwd("r3".into(), None, Some("   ".into())).cwd,
            None
        );
        assert_eq!(
            TerminalSpawner::remote_with_cwd("r4".into(), None, Some("~".into())).cwd,
            None
        );
        assert_eq!(
            TerminalSpawner::remote_with_cwd("r5".into(), None, Some(" ~ ".into())).cwd,
            None
        );
        assert_eq!(
            TerminalSpawner::remote_with_cwd("r6".into(), None, Some(" /srv/work ".into()))
                .cwd
                .as_deref(),
            Some("/srv/work")
        );
    }

    #[test]
    fn local_spawner_expands_tilde_to_absolute_path_never_literal_tilde() {
        let spawner = TerminalSpawner::default();
        let home_opts = spawner.local("l1".into(), None, Some("~".into()));
        assert_ne!(home_opts.cwd.as_deref(), Some("~"));
        if let Some(ref p) = home_opts.cwd {
            assert!(
                std::path::Path::new(p).is_absolute(),
                "expected absolute expanded path, got {p:?}"
            );
        }
        let sub_opts = spawner.foreign_local("l2".into(), None, Some("~/work".into()));
        assert_ne!(sub_opts.cwd.as_deref(), Some("~/work"));
        if let Some(ref p) = sub_opts.cwd {
            assert!(
                std::path::Path::new(p).is_absolute() && p.ends_with("/work"),
                "expected absolute expanded ~/work path, got {p:?}"
            );
        }
    }

    /// A shorter reason replaces a longer one whole: no rows of the old one stay behind.
    #[test]
    fn a_new_reason_replaces_the_old_status_lines() {
        let long = "word ".repeat(usize::from(DEFAULT_COLS) / 2);
        let mut term = TerminalProvider::waiting(
            SurfaceId(9),
            Target::namespace("ns"),
            "t1".into(),
            None,
            &long,
            DEFAULT_CELL_SIZE,
        );
        let text = |term: &TerminalProvider| -> Vec<String> {
            let screen = term.cell_screen().unwrap();
            (0..screen.rows)
                .map(|r| {
                    screen
                        .row(r)
                        .iter()
                        .filter_map(|c| char::from_u32(c.content).filter(|&ch| ch != '\0'))
                        .collect::<String>()
                        .trim_end()
                        .to_owned()
                })
                .collect()
        };
        let rows = text(&term);
        assert!(
            rows.iter().filter(|r| !r.is_empty()).count() > 1,
            "{rows:?}"
        );
        term.wait("attaching");
        let rows = text(&term);
        assert_eq!(rows.last().map(String::as_str), Some("attaching"));
        assert!(
            rows[..rows.len() - 1].iter().all(String::is_empty),
            "the old reason's rows are gone: {rows:?}"
        );
    }

    #[test]
    fn a_waiting_terminal_says_why_acks_configures_and_ignores_input() {
        let mut term = TerminalProvider::waiting(
            SurfaceId(7),
            Target::namespace("ns"),
            "t1".into(),
            None,
            "g3d-termd is not running",
            DEFAULT_CELL_SIZE,
        );
        assert_eq!(term.meta().title, "t1");
        assert_eq!(term.termd_id(), Some("t1"));
        assert_eq!(term.waiting_why(), Some("g3d-termd is not running"));
        let msgs = term.poll(0.0);
        assert!(matches!(msgs[0], SurfaceMessage::Register { .. }));
        assert!(matches!(msgs[1], SurfaceMessage::Commit { .. }));
        let screen = term.cell_screen().unwrap();
        let last: String = screen
            .row(screen.rows - 1)
            .iter()
            .filter_map(|c| char::from_u32(c.content))
            .collect();
        assert!(
            last.starts_with("The terminal service is not running."),
            "{last:?}"
        );
        assert!(term.poll(0.0).is_empty(), "nothing new, nothing committed");

        term.handle_message(CompositorMessage::Configure {
            surface: SurfaceId(7),
            configure: WindowConfigure {
                serial: ConfigureSerial(3),
                width: 900.0,
                height: 540.0,
                depth: 0.0,
                flags: WindowStateFlags::default(),
            },
        });
        match &term.poll(0.0)[..] {
            [SurfaceMessage::Commit { ack_configure, .. }] => {
                assert_eq!(*ack_configure, Some(ConfigureSerial(3)));
            }
            other => panic!("a waiting window still acks its configure: {other:?}"),
        }
        term.handle_message(CompositorMessage::Input {
            surface: SurfaceId(7),
            event: SurfaceInput::Paste("ignored".into()),
        });
        term.wait("namespace left");
        assert!(matches!(
            term.poll(0.0)[..],
            [SurfaceMessage::Commit { .. }]
        ));

        let remote = TerminalProvider::waiting(
            SurfaceId(8),
            Target::bus_stream("/run/bus/stream.sock", "box", "agents"),
            "lead".into(),
            Some("box/agents/lead".into()),
            "dialing",
            DEFAULT_CELL_SIZE,
        );
        assert!(remote.is_remote());
        assert_eq!(remote.termd_id(), None);
        assert_eq!(
            remote.link_origin(),
            LinkOrigin::Remote {
                host: "box".to_owned()
            }
        );
    }

    #[test]
    fn resolve_screen_link_prefers_osc8_and_handles_soft_wrapped_file_refs() {
        let mut screen = Screen::new(24, 4);
        write_screen_line(&mut screen, 0, "Click docs here", rgb(0xff, 0xff, 0xff));
        screen
            .hyperlinks
            .push("https://example.org/osc8".to_owned());
        screen.link_spans.push(term_cells::LinkSpan {
            row: 0,
            start_col: 6,
            end_col: 10,
            link_id: 0,
        });
        let osc8 = resolve_screen_link_at_cell(
            &screen,
            7,
            0,
            None,
            LinkOrigin::Local,
            Some("workstation"),
        )
        .expect("osc8 hit");
        assert!(osc8.from_osc8);
        assert_eq!(
            osc8.kind,
            LinkKind::WebUrl("https://example.org/osc8".to_owned())
        );
        assert_eq!(
            osc8.cell_spans,
            vec![LogicalCellSpan {
                row: 0,
                col_start: 6,
                col_end: 10
            }]
        );

        // Local terminal with standard shell OSC 7 (`file://$HOSTNAME$PWD`) normalizes host to None.
        write_screen_line(&mut screen, 3, "src/lib.rs:9", rgb(0xff, 0xff, 0xff));
        let local_osc7 = resolve_screen_link_at_cell(
            &screen,
            2,
            3,
            Some("file://workstation.local/home/user/repo"),
            LinkOrigin::Local,
            Some("workstation"),
        )
        .expect("local osc7 hit");
        let lrf = local_osc7.resolved_file.expect("local resolved");
        assert_eq!(lrf.path, "/home/user/repo/src/lib.rs");
        assert_eq!(lrf.host, None);

        // Foreign host in OSC 7 (e.g. local terminal SSH'd elsewhere) stays tagged remote.
        let foreign_osc7 = resolve_screen_link_at_cell(
            &screen,
            2,
            3,
            Some("file://otherbox/srv/app"),
            LinkOrigin::Local,
            Some("workstation"),
        )
        .expect("foreign osc7 hit");
        assert_eq!(
            foreign_osc7.resolved_file.expect("foreign").host.as_deref(),
            Some("otherbox")
        );

        // Soft-wrapped plain-text relative file ref across rows 1..=2.
        write_screen_line(
            &mut screen,
            1,
            "see ../docs/stage-guide.",
            rgb(0xff, 0xff, 0xff),
        );
        screen.wrapped[1] = true;
        write_screen_line(&mut screen, 2, "md:42:3 ok", rgb(0xff, 0xff, 0xff));
        let wrapped = resolve_screen_link_at_cell(
            &screen,
            2,
            2,
            Some("/workspace/repo/src"),
            LinkOrigin::Remote {
                host: "buildbox".to_owned(),
            },
            Some("workstation"),
        )
        .expect("wrapped file hit");
        assert!(!wrapped.from_osc8);
        assert_eq!(
            wrapped.origin,
            LinkOrigin::Remote {
                host: "buildbox".to_owned()
            }
        );
        let rf = wrapped.resolved_file.expect("resolved file");
        assert_eq!(rf.path, "/workspace/repo/docs/stage-guide.md");
        assert_eq!(rf.line, Some(42));
        assert_eq!(rf.col, Some(3));
        assert_eq!(rf.host.as_deref(), Some("buildbox"));
        assert_eq!(
            wrapped.cell_spans,
            vec![
                LogicalCellSpan {
                    row: 1,
                    col_start: 4,
                    col_end: 24
                },
                LogicalCellSpan {
                    row: 2,
                    col_start: 0,
                    col_end: 7
                },
            ]
        );
    }

    fn mock_terminal(lines: &[&str], modes: term_cells::Modes, focused: bool) -> TerminalProvider {
        let mut screen = Screen::new(32, 6);
        for (r, line) in lines.iter().enumerate() {
            write_screen_line(&mut screen, r as u16, line, rgb(0xff, 0xff, 0xff));
        }
        let mut term = TerminalProvider::waiting(
            SurfaceId(99),
            Target::namespace("test"),
            "mock-term".into(),
            None,
            "mock",
            (10.0, 20.0),
        );
        term.cached_screen = Arc::new(screen);
        term.backend = TerminalBackend::Mock {
            handle: 7,
            role: Role::Own,
            reconnecting: false,
            modes,
            sent: Vec::new(),
            pending_refusal: false,
            pending_screens: std::collections::VecDeque::new(),
        };
        term.last_visible_sent = Some(true);
        term.last_pace_hz_sent = Some(term_session::DEFAULT_PACE_HZ);
        term.focused = focused;
        term
    }

    fn take_mock_sent(term: &mut TerminalProvider) -> Vec<MockSent> {
        match &mut term.backend {
            TerminalBackend::Mock { sent, .. } => std::mem::take(sent),
            _ => panic!("expected mock backend"),
        }
    }

    #[test]
    fn drag_slop_multi_click_shift_extend_block_and_copy_clear() {
        let mut term = mock_terminal(
            &["hello world foo", "alpha beta  bar", "gamma delta baz"],
            term_cells::Modes::default(),
            true,
        );
        term.set_config(TerminalConfig {
            copy_on_select: true,
            ..TerminalConfig::default()
        });
        let t0 = Instant::now();

        // 1. Movement below DRAG_SLOP_PX (3px < 4px) does not start a selection.
        term.handle_input_at(
            SurfaceInput::PointerButton {
                button: MouseButton::Left,
                pressed: true,
                x: 2.0,
                y: 5.0,
                mods: Modifiers::default(),
            },
            t0,
            false,
        );
        term.handle_input_at(
            SurfaceInput::PointerMotion {
                x: 5.0,
                y: 5.0,
                mods: Modifiers::default(),
            },
            t0,
            false,
        );
        term.handle_input_at(
            SurfaceInput::PointerButton {
                button: MouseButton::Left,
                pressed: false,
                x: 5.0,
                y: 5.0,
                mods: Modifiers::default(),
            },
            t0,
            false,
        );
        assert!(!term.has_selection());
        assert_eq!(term.take_copy_on_select(), None);

        // 2. Drag >= DRAG_SLOP_PX selects cell range, copy_on_select emits on release,
        //    and copy_and_clear_selection copies & clears automatically.
        let t1 = t0 + Duration::from_secs(1);
        term.handle_input_at(
            SurfaceInput::PointerButton {
                button: MouseButton::Left,
                pressed: true,
                x: 1.0,
                y: 5.0,
                mods: Modifiers::default(),
            },
            t1,
            false,
        );
        term.handle_input_at(
            SurfaceInput::PointerMotion {
                x: 52.0,
                y: 5.0,
                mods: Modifiers::default(),
            },
            t1,
            false,
        );
        term.handle_input_at(
            SurfaceInput::PointerButton {
                button: MouseButton::Left,
                pressed: false,
                x: 52.0,
                y: 5.0,
                mods: Modifiers::default(),
            },
            t1,
            false,
        );
        assert!(term.take_selection_dirty());
        assert_eq!(term.take_copy_on_select().as_deref(), Some("hello"));
        assert_eq!(term.copy_and_clear_selection().as_deref(), Some("hello"));
        assert!(!term.has_selection());
        assert!(term.take_selection_dirty());
        // Passive hover motion (no active drag) must not dirty selection or request a redraw.
        term.handle_input_at(
            SurfaceInput::PointerMotion {
                x: 80.0,
                y: 25.0,
                mods: Modifiers::default(),
            },
            t1,
            false,
        );
        assert!(!term.take_selection_dirty());

        // 3. Multi-click cycle: 1=arm, 2=word, 3=line, 4=cell (clears & arms).
        let t2 = t1 + Duration::from_secs(1);
        for (step, dt_ms) in [(1, 0), (2, 80), (3, 160), (4, 240)] {
            let at = t2 + Duration::from_millis(dt_ms);
            term.handle_input_at(
                SurfaceInput::PointerButton {
                    button: MouseButton::Left,
                    pressed: true,
                    x: 65.0,
                    y: 10.0,
                    mods: Modifiers::default(),
                },
                at,
                false,
            );
            term.handle_input_at(
                SurfaceInput::PointerButton {
                    button: MouseButton::Left,
                    pressed: false,
                    x: 65.0,
                    y: 10.0,
                    mods: Modifiers::default(),
                },
                at,
                false,
            );
            match step {
                1 => assert!(!term.has_selection()),
                2 => assert_eq!(term.take_copy_on_select().as_deref(), Some("world")),
                3 => assert_eq!(
                    term.take_copy_on_select().as_deref(),
                    Some("hello world foo")
                ),
                4 => assert!(!term.has_selection(), "4th click wraps back to cell mode"),
                _ => unreachable!(),
            }
        }

        // 4. Shift+Click extends an existing selection.
        let t3 = t2 + Duration::from_secs(1);
        // Double-click "hello" at col 2, row 0.
        for dt_ms in [0, 50] {
            let at = t3 + Duration::from_millis(dt_ms);
            term.handle_input_at(
                SurfaceInput::PointerButton {
                    button: MouseButton::Left,
                    pressed: true,
                    x: 22.0,
                    y: 10.0,
                    mods: Modifiers::default(),
                },
                at,
                false,
            );
            term.handle_input_at(
                SurfaceInput::PointerButton {
                    button: MouseButton::Left,
                    pressed: false,
                    x: 22.0,
                    y: 10.0,
                    mods: Modifiers::default(),
                },
                at,
                false,
            );
        }
        assert_eq!(term.take_copy_on_select().as_deref(), Some("hello"));
        let shift = Modifiers {
            shift: true,
            ..Modifiers::default()
        };
        term.handle_input_at(
            SurfaceInput::PointerButton {
                button: MouseButton::Left,
                pressed: true,
                x: 85.0,
                y: 10.0,
                mods: shift,
            },
            t3 + Duration::from_millis(120),
            false,
        );
        term.handle_input_at(
            SurfaceInput::PointerButton {
                button: MouseButton::Left,
                pressed: false,
                x: 85.0,
                y: 10.0,
                mods: shift,
            },
            t3 + Duration::from_millis(130),
            false,
        );
        assert_eq!(term.take_copy_on_select().as_deref(), Some("hello world"));

        // 5. Super+Alt+Drag performs rectangular block selection.
        let block_mods = Modifiers {
            alt: true,
            super_key: true,
            ..Modifiers::default()
        };
        let t4 = t3 + Duration::from_secs(1);
        term.handle_input_at(
            SurfaceInput::PointerButton {
                button: MouseButton::Left,
                pressed: true,
                x: 60.0,
                y: 5.0,
                mods: block_mods,
            },
            t4,
            false,
        );
        term.handle_input_at(
            SurfaceInput::PointerMotion {
                x: 100.0,
                y: 45.0,
                mods: block_mods,
            },
            t4,
            false,
        );
        term.handle_input_at(
            SurfaceInput::PointerButton {
                button: MouseButton::Left,
                pressed: false,
                x: 100.0,
                y: 45.0,
                mods: block_mods,
            },
            t4,
            false,
        );
        assert!(term.selection_bounds().expect("block bounds").block);
        assert_eq!(
            term.copy_and_clear_selection().as_deref(),
            Some("worl\nbeta\ndelt")
        );

        // 6. Middle-click requests PRIMARY paste.
        term.handle_input_at(
            SurfaceInput::PointerButton {
                button: MouseButton::Middle,
                pressed: true,
                x: 10.0,
                y: 10.0,
                mods: Modifiers::default(),
            },
            t4,
            false,
        );
        assert!(term.take_middle_paste_request());
        assert!(!term.take_middle_paste_request());
    }

    #[test]
    fn tui_mouse_tracking_suppresses_unfocused_dedups_motion_and_allows_shift_bypass() {
        let tui_modes = term_cells::Modes {
            mouse: MouseTracking::Button,
            ..term_cells::Modes::default()
        };
        let mut term = mock_terminal(&["vim buffer text"], tui_modes, false);
        let t0 = Instant::now();

        // While unfocused, TUI click + drag + release is suppressed (zero Mouse events sent).
        term.handle_input_at(
            SurfaceInput::PointerButton {
                button: MouseButton::Left,
                pressed: true,
                x: 12.0,
                y: 5.0,
                mods: Modifiers::default(),
            },
            t0,
            false,
        );
        term.handle_input_at(
            SurfaceInput::PointerMotion {
                x: 42.0,
                y: 5.0,
                mods: Modifiers::default(),
            },
            t0,
            false,
        );
        term.handle_input_at(
            SurfaceInput::PointerButton {
                button: MouseButton::Left,
                pressed: false,
                x: 42.0,
                y: 5.0,
                mods: Modifiers::default(),
            },
            t0,
            false,
        );
        assert!(
            take_mock_sent(&mut term).is_empty(),
            "click-to-focus on MouseTracking TUI must not send mouse events"
        );

        // Once focused, pointer events forward with mods and deduplicate moves within the same cell.
        term.focused = true;
        assert!(!term.wants_text_cursor(Modifiers::default()));
        let ctrl = Modifiers {
            ctrl: true,
            ..Modifiers::default()
        };
        term.handle_input_at(
            SurfaceInput::PointerButton {
                button: MouseButton::Left,
                pressed: true,
                x: 11.0,
                y: 5.0,
                mods: ctrl,
            },
            t0,
            false,
        );
        // Same cell (col 1, row 0) -> deduplicated.
        term.handle_input_at(
            SurfaceInput::PointerMotion {
                x: 18.0,
                y: 8.0,
                mods: ctrl,
            },
            t0,
            false,
        );
        // Moves to cell (col 2, row 0) -> emitted once.
        term.handle_input_at(
            SurfaceInput::PointerMotion {
                x: 24.0,
                y: 8.0,
                mods: ctrl,
            },
            t0,
            false,
        );
        term.handle_input_at(
            SurfaceInput::PointerMotion {
                x: 28.0,
                y: 8.0,
                mods: ctrl,
            },
            t0,
            false,
        );
        term.handle_input_at(
            SurfaceInput::PointerButton {
                button: MouseButton::Left,
                pressed: false,
                x: 28.0,
                y: 8.0,
                mods: ctrl,
            },
            t0,
            false,
        );
        let sent = take_mock_sent(&mut term);
        assert_eq!(
            sent.len(),
            3,
            "expected press + 1 deduped move + release: {sent:?}"
        );
        assert!(matches!(
            &sent[0],
            MockSent::Mouse(m) if m.action == MouseAction::Press && m.col == 1.0 && m.mods == ["Control"]
        ));
        assert!(matches!(
            &sent[1],
            MockSent::Mouse(m) if m.action == MouseAction::Move && m.col == 2.0 && m.mods == ["Control"]
        ));
        assert!(matches!(
            &sent[2],
            MockSent::Mouse(m) if m.action == MouseAction::Release && m.col == 2.0
        ));

        // Holding Shift switches cursor to text I-beam and bypasses TUI mouse tracking even if
        // Shift is released mid-drag before mouse-up.
        let shift = Modifiers {
            shift: true,
            ..Modifiers::default()
        };
        assert!(term.wants_text_cursor(shift));
        let t1 = t0 + Duration::from_secs(1);
        term.handle_input_at(
            SurfaceInput::PointerButton {
                button: MouseButton::Left,
                pressed: true,
                x: 1.0,
                y: 5.0,
                mods: shift,
            },
            t1,
            false,
        );
        // Shift released mid-drag: still selects host text and never leaks to TUI.
        term.handle_input_at(
            SurfaceInput::PointerMotion {
                x: 32.0,
                y: 5.0,
                mods: Modifiers::default(),
            },
            t1,
            false,
        );
        term.handle_input_at(
            SurfaceInput::PointerButton {
                button: MouseButton::Left,
                pressed: false,
                x: 32.0,
                y: 5.0,
                mods: Modifiers::default(),
            },
            t1,
            false,
        );
        assert!(take_mock_sent(&mut term).is_empty());
        assert_eq!(term.copy_and_clear_selection().as_deref(), Some("vim"));
    }

    #[test]
    fn typing_clears_selection_while_modifiers_preserve_it_and_repeat_option_as_alt_flow() {
        let mut term = mock_terminal(&["hello world"], term_cells::Modes::default(), true);
        term.selection.set(&term.cached_screen, 0, 0, 5, 0, false);
        assert!(term.has_selection());

        // Modifier-only key press does NOT clear selection.
        term.handle_input_at(
            SurfaceInput::Key {
                key: "Meta".into(),
                code: Some("MetaLeft".into()),
                text: None,
                pressed: true,
                repeat: false,
                mods: Modifiers {
                    super_key: true,
                    ..Modifiers::default()
                },
            },
            Instant::now(),
            false,
        );
        assert!(term.has_selection());

        // Repeat + explicit active_option_as_alt flow into wire Key, and typing clears selection.
        term.set_active_option_as_alt(OptionAsAlt::True);
        term.handle_input_at(
            SurfaceInput::Key {
                key: "a".into(),
                code: Some("KeyA".into()),
                text: Some("a".into()),
                pressed: true,
                repeat: true,
                mods: Modifiers {
                    alt: true,
                    ..Modifiers::default()
                },
            },
            Instant::now(),
            false,
        );
        assert!(!term.has_selection());
        let sent = take_mock_sent(&mut term);
        assert!(matches!(
            sent.last(),
            Some(MockSent::Key(k))
                if k.action == Some(KeyAction::Repeat)
                    && k.option_as_alt == OptionAsAlt::True
                    && k.key == "a"
        ));
    }

    #[test]
    fn macos_legacy_key_rules_apply_only_on_macos_when_kitty_keyboard_is_off() {
        let opt = Modifiers {
            alt: true,
            ..Modifiers::default()
        };
        let cmd = Modifiers {
            super_key: true,
            ..Modifiers::default()
        };
        let cmd_opt = Modifiers {
            alt: true,
            super_key: true,
            ..Modifiers::default()
        };
        // Option+Left/Right -> ESC b / ESC f
        assert_eq!(
            macos_legacy_key_action(
                true,
                0,
                true,
                "ArrowLeft",
                Some("ArrowLeft"),
                None,
                opt,
                OptionAsAlt::True,
            ),
            MacosLegacyKeyAction::SendBytes(b"\x1bb")
        );
        assert_eq!(
            macos_legacy_key_action(
                true,
                0,
                false,
                "ArrowLeft",
                Some("ArrowLeft"),
                None,
                opt,
                OptionAsAlt::True,
            ),
            MacosLegacyKeyAction::Suppress
        );
        assert_eq!(
            macos_legacy_key_action(
                true,
                0,
                true,
                "ArrowRight",
                Some("ArrowRight"),
                None,
                opt,
                OptionAsAlt::True,
            ),
            MacosLegacyKeyAction::SendBytes(b"\x1bf")
        );
        // Cmd+Backspace -> Ctrl+U (\x15), unbound Cmd+Left/Right -> Ctrl+A/E (\x01/\x05)
        assert_eq!(
            macos_legacy_key_action(
                true,
                0,
                true,
                "Backspace",
                Some("Backspace"),
                None,
                cmd,
                OptionAsAlt::True,
            ),
            MacosLegacyKeyAction::SendBytes(b"\x15")
        );
        assert_eq!(
            macos_legacy_key_action(
                true,
                0,
                true,
                "ArrowLeft",
                Some("ArrowLeft"),
                None,
                cmd,
                OptionAsAlt::True,
            ),
            MacosLegacyKeyAction::SendBytes(b"\x01")
        );
        assert_eq!(
            macos_legacy_key_action(
                true,
                0,
                true,
                "ArrowRight",
                Some("ArrowRight"),
                None,
                cmd,
                OptionAsAlt::True,
            ),
            MacosLegacyKeyAction::SendBytes(b"\x05")
        );
        // Unbound Cmd+<char> suppressed; Cmd+Option+<char> suppressed when option_as_alt=False
        // (matching g3d-termd), forwarded when option_as_alt=True.
        assert_eq!(
            macos_legacy_key_action(
                true,
                0,
                true,
                "k",
                Some("KeyK"),
                Some("k"),
                cmd,
                OptionAsAlt::True,
            ),
            MacosLegacyKeyAction::Suppress
        );
        assert_eq!(
            macos_legacy_key_action(
                true,
                0,
                true,
                "å",
                Some("KeyA"),
                Some("å"),
                cmd_opt,
                OptionAsAlt::False,
            ),
            MacosLegacyKeyAction::Suppress
        );
        assert_eq!(
            macos_legacy_key_action(
                true,
                0,
                true,
                "b",
                Some("KeyB"),
                Some("b"),
                cmd_opt,
                OptionAsAlt::True,
            ),
            MacosLegacyKeyAction::Forward
        );
        assert_eq!(
            macos_legacy_key_action(
                true,
                0,
                true,
                "Enter",
                Some("Enter"),
                None,
                cmd,
                OptionAsAlt::True,
            ),
            MacosLegacyKeyAction::Forward
        );
        assert_eq!(
            macos_legacy_key_action(
                true,
                1,
                true,
                "ArrowLeft",
                Some("ArrowLeft"),
                None,
                opt,
                OptionAsAlt::True,
            ),
            MacosLegacyKeyAction::Forward
        );
        assert_eq!(
            macos_legacy_key_action(
                true,
                1,
                true,
                "k",
                Some("KeyK"),
                Some("k"),
                cmd,
                OptionAsAlt::True,
            ),
            MacosLegacyKeyAction::Forward
        );
        assert_eq!(
            macos_legacy_key_action(
                false,
                0,
                true,
                "ArrowLeft",
                Some("ArrowLeft"),
                None,
                opt,
                OptionAsAlt::Auto,
            ),
            MacosLegacyKeyAction::Forward
        );
        assert_eq!(
            macos_legacy_key_action(
                false,
                0,
                true,
                "k",
                Some("KeyK"),
                Some("k"),
                cmd,
                OptionAsAlt::Auto,
            ),
            MacosLegacyKeyAction::Forward
        );
    }

    #[test]
    fn scrollback_selection_sync_handles_same_tick_and_both_split_tick_orderings() {
        let screen = Screen::new(20, 6);
        let full_scrollback_delta = term_session::ScreenFillDelta {
            resized: false,
            scrolled_top: 0,
            within_margins: false,
            rewritten_cols: vec![(0, 20); 6],
            vt_errors: 0,
            scrollback_repaint: true,
        };

        // 1. Same-tick: ViewReply + scrollback FULL arrive together -> shifts cleanly, never clears.
        let mut sel = TerminalSelection::new();
        sel.set(&screen, 2, 1, 8, 1, false);
        let (mut disp, mut pending) = (0u64, false);
        assert!(sync_selection_after_screen_poll(
            &mut sel,
            &screen,
            &mut disp,
            &mut pending,
            2,
            Some(&full_scrollback_delta),
        ));
        assert_eq!((sel.r0, sel.r1), (3, 3));
        assert_eq!((disp, pending), (2, false));

        // 2. Split-tick (ViewReply first, FULL second): tick 1 holds alignment on old screen,
        //    tick 2 shifts cleanly on scrollback_repaint without overlaps_rewritten clearing it.
        let mut sel = TerminalSelection::new();
        sel.set(&screen, 2, 1, 8, 1, false);
        let (mut disp, mut pending) = (0u64, false);
        assert!(!sync_selection_after_screen_poll(
            &mut sel,
            &screen,
            &mut disp,
            &mut pending,
            2,
            None,
        ));
        assert_eq!((sel.r0, sel.r1, disp), (1, 1, 0));
        assert!(sync_selection_after_screen_poll(
            &mut sel,
            &screen,
            &mut disp,
            &mut pending,
            2,
            Some(&full_scrollback_delta),
        ));
        assert_eq!((sel.r0, sel.r1, disp, pending), (3, 3, 2, false));

        // 3. Split-tick (FULL first, ViewReply second): tick 1 preserves selection across full
        //    repaint, tick 2 applies the deferred shift when ViewReply lands.
        let mut sel = TerminalSelection::new();
        sel.set(&screen, 2, 1, 8, 1, false);
        let (mut disp, mut pending) = (0u64, false);
        assert!(!sync_selection_after_screen_poll(
            &mut sel,
            &screen,
            &mut disp,
            &mut pending,
            0,
            Some(&full_scrollback_delta),
        ));
        assert_eq!((sel.r0, sel.r1, disp, pending), (1, 1, 0, true));
        assert!(sync_selection_after_screen_poll(
            &mut sel,
            &screen,
            &mut disp,
            &mut pending,
            2,
            None,
        ));
        assert_eq!((sel.r0, sel.r1, disp, pending), (3, 3, 2, false));

        // 4. Normal live rewrite (scrollback_repaint == false) over selected cols still clears.
        let live_rewrite = term_session::ScreenFillDelta {
            rewritten_cols: vec![(0, 0), (0, 0), (0, 0), (0, 10)],
            ..term_session::ScreenFillDelta::default()
        };
        assert!(sync_selection_after_screen_poll(
            &mut sel,
            &screen,
            &mut disp,
            &mut pending,
            2,
            Some(&live_rewrite),
        ));
        assert!(sel.is_empty());
    }

    #[test]
    fn live_cell_height_config_updates_constraints_and_resizes_terminal() {
        let mut term = mock_terminal(&["hello"], term_cells::Modes::default(), true);
        term.handle_message(CompositorMessage::Configure {
            surface: SurfaceId(99),
            configure: WindowConfigure {
                serial: ConfigureSerial(1),
                width: 900.0,
                height: 600.0,
                depth: 0.0,
                flags: WindowStateFlags::default(),
            },
        });
        let _ = take_mock_sent(&mut term);
        assert_eq!(term.cell_size(), (10.0, 20.0));
        assert_eq!(term.meta().constraints.step_y, Some(20.0));

        // Patching cell_height to 24px updates cell_size immediately (aspect-locked), emits
        // UpdateMeta with refreshed SizeConstraints, and reflows desired PTY cols × rows at t = 0.
        term.set_config(TerminalConfig {
            cell_height: 24.0,
            ..TerminalConfig::default()
        });
        assert_eq!(term.cell_size(), (11.0, 24.0));
        assert_eq!(term.meta().constraints.step_x, Some(11.0));
        assert_eq!(term.meta().constraints.step_y, Some(24.0));
        assert_eq!(term.desired_cells, (81, 25));
        assert_eq!(take_mock_sent(&mut term), vec![MockSent::Resize(81, 25)]);
        let msgs = term.poll(0.0);
        assert!(
            msgs.iter().any(|m| matches!(
                m,
                SurfaceMessage::UpdateMeta {
                    constraints: Some(c),
                    ..
                } if c.step_x == Some(11.0) && c.step_y == Some(24.0)
            )),
            "cell_height change must emit UpdateMeta with updated SizeConstraints: {msgs:?}"
        );
        assert!(
            msgs.iter()
                .any(|m| matches!(m, SurfaceMessage::Commit { .. })),
            "cell_height change must emit Commit with updated pixel size"
        );
    }

    #[test]
    fn simplified_durable_ownership_resizes_unfocused_attach_never_reverts_on_blur_and_isolates_foreign(
    ) {
        // 1. Policy matrix: ZERO transient leases anywhere.
        for home in [true, false] {
            for isolated in [true, false] {
                let passive = attach_take_options(
                    home,
                    isolated,
                    AttachResizeTrigger::PassiveConfigure,
                    106,
                    54,
                );
                assert!(passive.if_vacant, "passive configure must be vacant-only");
                assert!(!passive.transient, "transient leases are removed");
                assert_eq!(passive.size, Some((106, 54)));

                let focus = attach_take_options(
                    home,
                    isolated,
                    AttachResizeTrigger::ExplicitFocus,
                    106,
                    54,
                );
                assert!(!focus.transient, "transient leases are removed");
                if isolated && !home {
                    assert!(
                        focus.if_vacant && focus.size == Some((106, 54)),
                        "isolated Stage must never steal foreign terminal ownership even on focus"
                    );
                } else {
                    assert!(
                        !focus.if_vacant && focus.size.is_none(),
                        "home or primary Stage takes durable ownership on explicit focus"
                    );
                }
            }
        }

        // 2. Unfocused foreign Role::Attach terminal (e.g. agents/* when sidebar closes) attempts
        //    vacant-only durable take+resize immediately; blur emits ZERO commands (no revert!).
        let mut term = mock_terminal(&["agent"], term_cells::Modes::default(), false);
        term.set_home_namespace(false);
        term.set_isolated(false);
        if let TerminalBackend::Mock { role, .. } = &mut term.backend {
            *role = Role::Attach;
        }
        term.handle_message(CompositorMessage::Configure {
            surface: SurfaceId(99),
            configure: WindowConfigure {
                serial: ConfigureSerial(1),
                width: 1060.0,
                height: 1080.0,
                depth: 0.0,
                flags: WindowStateFlags::default(),
            },
        });
        assert_eq!(
            take_mock_sent(&mut term),
            vec![MockSent::TakeAndResize(
                106,
                54,
                TakeOptions {
                    size: Some((106, 54)),
                    if_vacant: true,
                    transient: false,
                    ..TakeOptions::default()
                }
            )]
        );

        // Simulated refusal (`owned` by another client): poll resets last_sent_cells so a
        // subsequent configure at the same size or explicit focus retries cleanly!
        if let TerminalBackend::Mock {
            pending_refusal, ..
        } = &mut term.backend
        {
            *pending_refusal = true;
        }
        let _ = term.poll(0.016);
        term.handle_message(CompositorMessage::Focus {
            surface: SurfaceId(99),
            focused: true,
        });
        assert_eq!(
            take_mock_sent(&mut term),
            vec![MockSent::TakeAndResize(106, 54, TakeOptions::default())]
        );

        // Once promoted to durable Role::Own, blur does NOTHING and unfocused sidebar toggle
        // resizes directly!
        if let TerminalBackend::Mock { role, .. } = &mut term.backend {
            *role = Role::Own;
        }
        term.handle_message(CompositorMessage::Focus {
            surface: SurfaceId(99),
            focused: false,
        });
        assert!(
            take_mock_sent(&mut term).is_empty(),
            "blur must never release ownership or revert PTY size"
        );
        term.handle_message(CompositorMessage::Configure {
            surface: SurfaceId(99),
            configure: WindowConfigure {
                serial: ConfigureSerial(2),
                width: 840.0,
                height: 1080.0,
                depth: 0.0,
                flags: WindowStateFlags::default(),
            },
        });
        assert_eq!(take_mock_sent(&mut term), vec![MockSent::Resize(84, 54)]);

        // 3. Role::Watch never resizes on Configure or Focus.
        if let TerminalBackend::Mock { role, .. } = &mut term.backend {
            *role = Role::Watch;
        }
        term.handle_message(CompositorMessage::Configure {
            surface: SurfaceId(99),
            configure: WindowConfigure {
                serial: ConfigureSerial(3),
                width: 1200.0,
                height: 1080.0,
                depth: 0.0,
                flags: WindowStateFlags::default(),
            },
        });
        term.handle_message(CompositorMessage::Focus {
            surface: SurfaceId(99),
            focused: true,
        });
        assert!(take_mock_sent(&mut term).is_empty());

        // 4. Isolated foreign terminal stays strictly vacant-only durable even on Focus(true).
        let mut iso_foreign = mock_terminal(&["def"], term_cells::Modes::default(), false);
        iso_foreign.set_home_namespace(false);
        iso_foreign.set_isolated(true);
        if let TerminalBackend::Mock { role, .. } = &mut iso_foreign.backend {
            *role = Role::Attach;
        }
        iso_foreign.desired_cells = (88, 26);
        iso_foreign.handle_message(CompositorMessage::Focus {
            surface: SurfaceId(99),
            focused: true,
        });
        assert_eq!(
            take_mock_sent(&mut iso_foreign),
            vec![MockSent::TakeAndResize(
                88,
                26,
                TakeOptions {
                    size: Some((88, 26)),
                    if_vacant: true,
                    transient: false,
                    ..TakeOptions::default()
                }
            )]
        );

        // 5. `TerminalSpawner::foreign_local` preserves cwd/argv without leaking this Stage's
        //    `GLYPH_STAGE_SOCKET` or `WAYLAND_DISPLAY` into a foreign namespace.
        let mut spawner = TerminalSpawner::default();
        spawner.set_env(stage_terminal_env(
            Some("glyph-stage-123"),
            Some(std::path::Path::new("/run/user/1000")),
            Some(std::path::Path::new(
                "/run/user/1000/control-live-play.sock",
            )),
        ));
        let home_opts = spawner.local("t1".into(), None, Some("/tmp".into()));
        assert!(home_opts
            .env
            .as_ref()
            .is_some_and(|e| e.contains_key("GLYPH_STAGE_SOCKET")));
        let foreign_opts =
            spawner.foreign_local("t2".into(), Some(vec!["sh".into()]), Some("/tmp".into()));
        assert_eq!(foreign_opts.cwd.as_deref(), Some("/tmp"));
        assert_eq!(foreign_opts.argv, Some(vec!["sh".to_owned()]));
        assert!(
            foreign_opts.env.is_none(),
            "foreign-namespace spawns must not leak this Stage's socket/Wayland env"
        );
    }

    #[test]
    fn terminal_zoom_aspect_locked_integer_scaling_narrow_split_reflow_and_instant_repeat() {
        // 1. Exact integer-snapped (cw, ch) derivation preserving default (9, 20) at 20px.
        assert_eq!(
            derive_terminal_cell_size(20.0, DEFAULT_FONT_ASPECT),
            (9.0, 20.0)
        );
        assert_eq!(
            derive_terminal_cell_size(12.0, DEFAULT_FONT_ASPECT),
            (6.0, 12.0)
        );
        assert_eq!(
            derive_terminal_cell_size(24.0, DEFAULT_FONT_ASPECT),
            (11.0, 24.0)
        );
        assert_eq!(
            derive_terminal_cell_size(48.0, DEFAULT_FONT_ASPECT),
            (22.0, 48.0)
        );

        // 2. Fixed narrow split (200x240px): zooming updates cell_size immediately, emits updated
        //    SizeConstraints, and reflows (cols, rows) strictly inside the narrow slot at t = 0.
        let mut term = mock_terminal(&["narrow"], term_cells::Modes::default(), true);
        term.cell_size = DEFAULT_CELL_SIZE;
        term.set_font_aspect(DEFAULT_FONT_ASPECT);
        term.handle_message(CompositorMessage::Configure {
            surface: SurfaceId(99),
            configure: WindowConfigure {
                serial: ConfigureSerial(1),
                width: 200.0,
                height: 240.0,
                depth: 0.0,
                flags: WindowStateFlags::default(),
            },
        });
        assert_eq!(term.cell_size(), (9.0, 20.0));
        assert_eq!(term.desired_cells(), (22, 12));
        term.push_mock_screen_for_test(Screen::new(22, 12));
        let _ = take_mock_sent(&mut term);
        let _ = term.poll(0.0);

        // Zoom in: cell_size updates + PTY resize sent immediately!
        let (changed, px) = term.step_font_size(TERMINAL_ZOOM_STEP_PX);
        assert!(changed);
        assert_eq!(px, 22.0);
        assert_eq!(term.font_size_override(), Some(22.0));
        let expected_22 = derive_terminal_cell_size(22.0, DEFAULT_FONT_ASPECT);
        assert_eq!(term.cell_size(), expected_22);
        let (cw, ch) = term.cell_size();
        let (cols, rows) = term.desired_cells();
        assert!(f32::from(cols) * cw <= 200.0 + 1e-3);
        assert!(f32::from(rows) * ch <= 240.0 + 1e-3);
        assert_eq!(
            take_mock_sent(&mut term),
            vec![MockSent::Resize(cols, rows)]
        );
        let msgs = term.poll(0.0);
        assert!(
            msgs.iter().any(|m| matches!(
                m,
                SurfaceMessage::UpdateMeta {
                    constraints: Some(c),
                    ..
                } if c.step_x == Some(cw) && c.step_y == Some(ch) && c.min_width <= 180.0
            )),
            "zoom must emit updated SizeConstraints with min_width <= 180px: {msgs:?}"
        );

        // 3. Rapid repeated steps update cell_size and send PTY resize on EVERY step (zero debounce!).
        let (changed1, px1) = term.step_font_size(TERMINAL_ZOOM_STEP_PX);
        assert!(changed1 && px1 == 24.0);
        assert_eq!(term.cell_size(), (11.0, 24.0));
        let (c24, r24) = term.desired_cells();
        assert_eq!(take_mock_sent(&mut term), vec![MockSent::Resize(c24, r24)]);

        let (changed2, px2) = term.step_font_size(TERMINAL_ZOOM_STEP_PX);
        assert!(changed2 && px2 == 26.0);
        assert_eq!(
            term.cell_size(),
            derive_terminal_cell_size(26.0, DEFAULT_FONT_ASPECT)
        );
        let (c26, r26) = term.desired_cells();
        assert_eq!(take_mock_sent(&mut term), vec![MockSent::Resize(c26, r26)]);

        // 4. Extreme 48px zoom inside 200x240 narrow slot still fits without right-edge overflow.
        let _ = term.set_font_size_override(Some(48.0));
        assert_eq!(term.cell_size(), (22.0, 48.0));
        let (c48, r48) = term.desired_cells();
        assert_eq!((c48, r48), (9, 5));
        assert!(f32::from(c48) * 22.0 <= 200.0);
        assert!(f32::from(r48) * 48.0 <= 240.0);
        let _ = take_mock_sent(&mut term);

        // 5. Settings default change does NOT clobber an overridden terminal, but reset restores
        //    the new Settings default immediately.
        let cfg = TerminalConfig {
            cell_height: 24.0,
            ..TerminalConfig::default()
        };
        term.set_config(cfg);
        assert_eq!(
            term.effective_font_px(),
            48.0,
            "override must survive Settings default update"
        );
        let (reset_changed, reset_px) = term.reset_font_size();
        assert!(reset_changed);
        assert_eq!(reset_px, 24.0);
        assert_eq!(term.font_size_override(), None);
        assert_eq!(term.cell_size(), (11.0, 24.0));
        let (rc, rr) = term.desired_cells();
        assert_eq!(take_mock_sent(&mut term), vec![MockSent::Resize(rc, rr)]);
    }

    #[test]
    fn sticky_override_clears_on_default_and_focused_attach_font_size_uses_explicit_focus() {
        let cfg = |serial: u64, w: f32, h: f32| CompositorMessage::Configure {
            surface: SurfaceId(101),
            configure: WindowConfigure {
                serial: ConfigureSerial(serial),
                width: w,
                height: h,
                depth: 0.0,
                flags: WindowStateFlags::default(),
            },
        };

        // 1. Stepping +2px then -2px back to global default (20px) clears font_size_override to
        //    None so a subsequent Settings cell_height update resizes the terminal cleanly!
        let mut term = TerminalProvider::mock_for_stage_test(
            SurfaceId(101),
            Target::namespace("test"),
            "sticky-clear".into(),
            Role::Own,
            80,
            24,
            DEFAULT_CELL_SIZE,
        );
        term.handle_message(cfg(1, 720.0, 480.0));
        let _ = take_mock_sent(&mut term);

        let (ch_up, px_up) = term.step_font_size(TERMINAL_ZOOM_STEP_PX);
        assert!(ch_up && px_up == 22.0);
        assert_eq!(term.font_size_override(), Some(22.0));

        let (ch_back, px_back) = term.step_font_size(-TERMINAL_ZOOM_STEP_PX);
        assert!(ch_back && px_back == 20.0);
        assert_eq!(
            term.font_size_override(),
            None,
            "stepping back onto global default 20px must clear font_size_override to None"
        );

        // Settings changes default to 24px -> terminal MUST follow since override is None!
        let _ = take_mock_sent(&mut term);
        term.set_config(TerminalConfig {
            cell_height: 24.0,
            ..TerminalConfig::default()
        });
        assert_eq!(term.effective_font_px(), 24.0);
        assert_eq!(term.cell_size(), (11.0, 24.0));
        assert!(!take_mock_sent(&mut term).is_empty());

        // Setting explicit override equal to current default (24px) also leaves override == None.
        let _ = term.set_font_size_override(Some(24.0));
        assert_eq!(term.font_size_override(), None);

        // 2. Focused Role::Attach terminal uses ExplicitFocus (if_vacant: false) on font-size
        //    changes (zoom AND Settings), while unfocused Role::Attach keeps PassiveConfigure!
        let mut focused_att = TerminalProvider::mock_for_stage_test(
            SurfaceId(102),
            Target::namespace("foreign"),
            "foc-attach".into(),
            Role::Attach,
            80,
            24,
            DEFAULT_CELL_SIZE,
        );
        focused_att.set_home_namespace(false);
        focused_att.set_isolated(false);
        focused_att.handle_message(cfg(1, 720.0, 480.0));
        focused_att.handle_message(CompositorMessage::Focus {
            surface: SurfaceId(102),
            focused: true,
        });
        let _ = take_mock_sent(&mut focused_att);

        let _ = focused_att.step_font_size(TERMINAL_ZOOM_STEP_PX);
        let zoom_sent = take_mock_sent(&mut focused_att);
        assert!(
            matches!(
                zoom_sent.as_slice(),
                [MockSent::TakeAndResize(_, _, opts)] if !opts.if_vacant && !opts.transient
            ),
            "focused Role::Attach zoom must pass ExplicitFocus (if_vacant=false), got {zoom_sent:?}"
        );

        let _ = focused_att.reset_font_size();
        let reset_sent = take_mock_sent(&mut focused_att);
        assert!(
            matches!(
                reset_sent.as_slice(),
                [MockSent::TakeAndResize(_, _, opts)] if !opts.if_vacant && !opts.transient
            ),
            "focused Role::Attach reset must pass ExplicitFocus (if_vacant=false), got {reset_sent:?}"
        );

        // Settings cell_height change on focused Role::Attach also uses ExplicitFocus!
        focused_att.set_config(TerminalConfig {
            cell_height: 24.0,
            ..TerminalConfig::default()
        });
        let cfg_sent = take_mock_sent(&mut focused_att);
        assert!(
            matches!(
                cfg_sent.as_slice(),
                [MockSent::TakeAndResize(_, _, opts)] if !opts.if_vacant && !opts.transient
            ),
            "focused Role::Attach Settings cell_height change must pass ExplicitFocus (if_vacant=false), got {cfg_sent:?}"
        );

        // Unfocused Role::Attach terminal updated by Settings stays PassiveConfigure (if_vacant=true)!
        let mut unfocused_att = TerminalProvider::mock_for_stage_test(
            SurfaceId(103),
            Target::namespace("foreign"),
            "unfoc-attach".into(),
            Role::Attach,
            80,
            24,
            DEFAULT_CELL_SIZE,
        );
        unfocused_att.set_home_namespace(false);
        unfocused_att.set_isolated(false);
        unfocused_att.handle_message(cfg(1, 720.0, 480.0));
        let _ = take_mock_sent(&mut unfocused_att);
        unfocused_att.set_config(TerminalConfig {
            cell_height: 24.0,
            ..TerminalConfig::default()
        });
        let unfoc_sent = take_mock_sent(&mut unfocused_att);
        assert!(
            matches!(
                unfoc_sent.as_slice(),
                [MockSent::TakeAndResize(_, _, opts)] if opts.if_vacant && !opts.transient
            ),
            "unfocused Role::Attach Settings cell_height change must stay PassiveConfigure (if_vacant=true), got {unfoc_sent:?}"
        );

        // 3. Reconnecting terminal zoom updates cell_size immediately and emits Commit while kept==true.
        let mut recon = TerminalProvider::mock_for_stage_test(
            SurfaceId(104),
            Target::namespace("test"),
            "reconnecting-zoom".into(),
            Role::Own,
            80,
            24,
            DEFAULT_CELL_SIZE,
        );
        recon.handle_message(cfg(1, 720.0, 480.0));
        let _ = recon.poll(0.0);
        recon.set_mock_reconnecting_for_test(true);
        let _ = recon.step_font_size(TERMINAL_ZOOM_STEP_PX);
        assert_eq!(
            recon.cell_size(),
            derive_terminal_cell_size(22.0, DEFAULT_FONT_ASPECT)
        );
        let msgs = recon.poll(0.0);
        assert!(
            msgs.iter()
                .any(|m| matches!(m, SurfaceMessage::Commit { .. })),
            "Reconnecting zoom must emit Commit even while kept==true"
        );
    }

    #[test]
    fn key_and_cells_present_latency_stamps_first_unanswered_and_drops_stale() {
        let t0 = Instant::now();
        let mut term = TerminalProvider::mock_for_stage_test(
            SurfaceId(201),
            Target::namespace("test"),
            "lat-term".into(),
            Role::Own,
            80,
            24,
            DEFAULT_CELL_SIZE,
        );

        let key_ev = |key: &str, code: &str, pressed: bool| SurfaceInput::Key {
            key: key.to_owned(),
            code: Some(code.to_owned()),
            text: pressed.then(|| key.to_owned()),
            pressed,
            repeat: false,
            mods: Modifiers::default(),
        };

        // Bare modifier press and key release must NOT stamp pending_key_at.
        term.handle_input_at(key_ev("Shift", "ShiftLeft", true), t0, false);
        term.handle_input_at(
            key_ev("a", "KeyA", false),
            t0 + Duration::from_millis(1),
            false,
        );
        term.note_fresh_cells_at(t0 + Duration::from_millis(5));
        let (k, c) = term.take_presented_latencies(t0 + Duration::from_millis(9));
        assert_eq!(k, None, "modifier/release must not stamp key_to_present");
        assert!((c.unwrap() - 4.0).abs() < 1e-6);

        // Key burst: press 'a' at t0+10ms, press 'b' at t0+12ms -> earliest key (t0+10ms) wins.
        let t_key1 = t0 + Duration::from_millis(10);
        let t_key2 = t0 + Duration::from_millis(12);
        term.handle_input_at(key_ev("a", "KeyA", true), t_key1, false);
        term.handle_input_at(key_ev("b", "KeyB", true), t_key2, false);

        // An unrelated present BEFORE any echo arrives must NOT emit or wipe pending_key_at.
        assert_eq!(
            term.take_presented_latencies(t0 + Duration::from_millis(13)),
            (None, None)
        );

        // First fresh CELLS commit at t0+16ms, second at t0+19ms -> first cells stamp (16ms) wins.
        term.note_fresh_cells_at(t0 + Duration::from_millis(16));
        term.note_fresh_cells_at(t0 + Duration::from_millis(19));

        // Present at t0+26ms: key_to_present = 26 - 10 = 16ms, cells_to_present = 26 - 16 = 10ms.
        let (key_ms, cells_ms) = term.take_presented_latencies(t0 + Duration::from_millis(26));
        assert!((key_ms.unwrap() - 16.0).abs() < 1e-6);
        assert!((cells_ms.unwrap() - 10.0).abs() < 1e-6);

        // Subsequent present with no new input/cells returns (None, None).
        assert_eq!(
            term.take_presented_latencies(t0 + Duration::from_millis(42)),
            (None, None)
        );

        // Swallowed key that never echoes (> 5s stale) must NOT pollute a later unrelated commit.
        let t_swallowed = t0 + Duration::from_millis(50);
        term.handle_input_at(key_ev("Escape", "Escape", true), t_swallowed, false);
        let t_later_cells = t_swallowed + Duration::from_secs(6);
        term.note_fresh_cells_at(t_later_cells);
        let (stale_key, later_cells) =
            term.take_presented_latencies(t_later_cells + Duration::from_millis(3));
        assert_eq!(stale_key, None, "stale unanswered key must expire cleanly");
        assert!((later_cells.unwrap() - 3.0).abs() < 1e-6);

        // Paste also stamps pending_key_at.
        let t_paste = t_later_cells + Duration::from_millis(10);
        term.handle_input_at(SurfaceInput::Paste("hello".into()), t_paste, false);
        term.note_fresh_cells_at(t_paste + Duration::from_millis(2));
        let (paste_key, paste_cells) =
            term.take_presented_latencies(t_paste + Duration::from_millis(7));
        assert!((paste_key.unwrap() - 7.0).abs() < 1e-6);
        assert!((paste_cells.unwrap() - 5.0).abs() < 1e-6);
    }

    #[test]
    fn silent_key_expires_after_500ms_without_tainting_later_key_or_output_while_echoed_stall_keeps_5s_cap(
    ) {
        let t0 = Instant::now();
        let mut term = TerminalProvider::mock_for_stage_test(
            SurfaceId(202),
            Target::namespace("test"),
            "silent-key-term".into(),
            Role::Own,
            80,
            24,
            DEFAULT_CELL_SIZE,
        );

        let key_ev = |key: &str, code: &str| SurfaceInput::Key {
            key: key.to_owned(),
            code: Some(code.to_owned()),
            text: (key.len() == 1).then(|| key.to_owned()),
            pressed: true,
            repeat: false,
            mods: Modifiers::default(),
        };

        // (a) Silent key (Escape) followed by a real echoing key ('a') after 600 ms must measure
        //     from the second key (10 ms), NOT +600 ms (610 ms).
        term.handle_input_at(key_ev("Escape", "Escape"), t0, false);
        let t_real_key = t0 + Duration::from_millis(600);
        term.handle_input_at(key_ev("a", "KeyA"), t_real_key, false);
        term.note_fresh_cells_at(t_real_key + Duration::from_millis(4));
        let (key_ms, cells_ms) =
            term.take_presented_latencies(t_real_key + Duration::from_millis(10));
        assert!(
            (key_ms.expect("real echoing key must record") - 10.0).abs() < 1e-6,
            "silent key 600 ms earlier must not inflate key_to_present (got {key_ms:?})"
        );
        assert!((cells_ms.unwrap() - 6.0).abs() < 1e-6);

        // (b) Silent key (Backspace on empty prompt) followed by unrelated background CELLS
        //     after 600 ms must NOT attribute that output to the silent key.
        let t1 = t_real_key + Duration::from_millis(50);
        term.handle_input_at(key_ev("Backspace", "Backspace"), t1, false);
        let t_bg_cells = t1 + Duration::from_millis(600);
        term.note_fresh_cells_at(t_bg_cells);
        let (bg_key_ms, bg_cells_ms) =
            term.take_presented_latencies(t_bg_cells + Duration::from_millis(5));
        assert_eq!(
            bg_key_ms, None,
            "unrelated background output 600 ms after silent key must not record key_to_present"
        );
        assert!((bg_cells_ms.unwrap() - 5.0).abs() < 1e-6);

        // (c) Once `pending_key_echoed == true`, the 5 s cap still holds so genuine long Stage
        //     render stalls (e.g. 1200 ms, even with another CELLS/key arriving mid-stall) are
        //     accurately measured instead of expiring at 500 ms.
        let t2 = t_bg_cells + Duration::from_millis(50);
        term.handle_input_at(key_ev("x", "KeyX"), t2, false);
        term.note_fresh_cells_at(t2 + Duration::from_millis(10));
        // Second CELLS at +700 ms and second key at +800 ms during a Stage render stall must NOT
        // wipe or reset the already-echoed pending key.
        term.note_fresh_cells_at(t2 + Duration::from_millis(700));
        term.handle_input_at(key_ev("y", "KeyY"), t2 + Duration::from_millis(800), false);
        let (stall_key_ms, stall_cells_ms) =
            term.take_presented_latencies(t2 + Duration::from_millis(1200));
        assert!(
            (stall_key_ms.expect("echoed render stall must stay under 5 s cap") - 1200.0).abs()
                < 1e-6,
            "expected 1200 ms echoed stall, got {stall_key_ms:?}"
        );
        assert!((stall_cells_ms.unwrap() - 1190.0).abs() < 1e-6);
    }
}
