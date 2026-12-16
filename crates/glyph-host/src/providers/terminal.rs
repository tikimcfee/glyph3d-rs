//! The terminal window ([`TerminalProvider`]): a `term-session` terminal shown as a cell grid,
//! which waits in place, keeping its last screen, while its namespace is down. Connections
//! belong to the app's `TerminalDirectory`; this file also holds the pure helpers around them:
//! key and mouse mapping, sizing, spawn options ([`TerminalSpawner`]), remote destinations
//! ([`parse_remote_tty_target`], reached through the bus's `stream.sock`, never `ssh`) and the
//! boot plan ([`select_boot_terminals`]).

use std::collections::{BTreeMap, HashSet};
use std::path::PathBuf;
use std::sync::Arc;

use glyph_port::{
    CompositorMessage, ContentKind, Modifiers, MouseButton, SurfaceInput, SurfaceMessage,
    SurfaceMeta, SurfaceProvider,
};
use glyph_ui::links::{classify_uri, is_same_host, link_at_byte, resolve_file_ref, LinkKind};
use glyph_wm::{ConfigureSerial, SizeConstraints, SurfaceId};
use term_cells::{rgb, Cell, LogicalCellSpan, MouseTracking, Screen};
use term_session::{
    Key, KeyAction, Mouse, MouseAction, MouseButton as WireMouseButton, OptionAsAlt,
    PanelConnState, Role, SpawnOptions, Target, TerminalSession, View,
};

use crate::links::{local_machine_hostname, LinkOrigin, ResolvedTerminalLink};

/// Default logical cell pitch `(width, height)` for discrete terminal sizing.
pub const DEFAULT_CELL_SIZE: (f32, f32) = (9.0, 18.0);
const MIN_COLS: u16 = 20;
const MIN_ROWS: u16 = 6;
const MAX_COLS: u16 = 1024;
const MAX_ROWS: u16 = 512;
const DEFAULT_COLS: u16 = 100;
const DEFAULT_ROWS: u16 = 32;

/// Convert a logical compositor configure `(width, height)` into discrete terminal `(cols, rows)`.
#[must_use]
pub fn configure_to_cells(width: f32, height: f32, cell_size: (f32, f32)) -> (u16, u16) {
    let cw = cell_size.0.max(1.0);
    let ch = cell_size.1.max(1.0);
    let w = if width.is_finite() { width } else { 0.0 };
    let h = if height.is_finite() { height } else { 0.0 };
    let cols = ((w / cw).floor() as i64).clamp(i64::from(MIN_COLS), i64::from(MAX_COLS)) as u16;
    let rows = ((h / ch).floor() as i64).clamp(i64::from(MIN_ROWS), i64::from(MAX_ROWS)) as u16;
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
        min_width: cw * f32::from(MIN_COLS),
        min_height: ch * f32::from(MIN_ROWS),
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

    /// Options for a local terminal: `command` (or the login shell) in `cwd`, with the env.
    #[must_use]
    pub fn local(
        &self,
        id: String,
        command: Option<Vec<String>>,
        cwd: Option<String>,
    ) -> SpawnOptions {
        let mut opts = Self::remote(id, command);
        opts.cwd = cwd.and_then(|dir| {
            let trimmed = dir.trim();
            (!trimmed.is_empty()).then(|| trimmed.to_owned())
        });
        if !self.env.is_empty() {
            opts.env = Some(self.env.clone());
        }
        opts
    }

    /// Options for a terminal on another host: the local env (this display) means nothing there.
    #[must_use]
    pub fn remote(id: String, command: Option<Vec<String>>) -> SpawnOptions {
        let mut opts = SpawnOptions::shell(id, DEFAULT_COLS, DEFAULT_ROWS);
        opts.argv = command.filter(|argv| !argv.is_empty());
        opts
    }
}

enum TerminalBackend {
    Live(Box<TerminalSession>),
    /// Not attached: its namespace is down, or an attach or spawn is under way. Keeps the last
    /// screen, with why on its bottom row.
    Waiting {
        why: String,
    },
}

/// Terminal surface provider implementing [`glyph_port::SurfaceProvider`]. One window, one
/// terminal (`target` and `id`) for its whole life: it waits while its namespace is down and
/// reattaches in place.
pub struct TerminalProvider {
    surface_id: SurfaceId,
    meta: SurfaceMeta,
    cell_size: (f32, f32),
    target: Target,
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
    /// A kill is under way: the window keeps its last screen and says so.
    closing: bool,
    /// A kept screen (waiting or closing) changed and is not committed yet.
    kept_dirty: bool,
    commit_serial: u64,
    content_gen: u64,
    pending_ack: Option<ConfigureSerial>,
    desired_cells: (u16, u16),
    last_sent_cells: (u16, u16),
    scroll_accum: f32,
    focused: bool,
    mouse_pressed: Option<MouseButton>,
    unregistered: bool,
    registered_emitted: bool,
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
            title,
            app_id: "glyph.terminal".to_owned(),
            kind: ContentKind::CellGrid,
            constraints: terminal_constraints(cell_size),
            initial_depth: 0.0,
            takes_key_focus: true,
        };
        Self {
            surface_id,
            meta,
            cell_size,
            target,
            id,
            unborn: None,
            backend: TerminalBackend::Waiting {
                why: why.to_owned(),
            },
            last_screen_gen: screen.generation,
            cached_screen: Arc::new(screen),
            kept_base: Arc::new(base),
            closing: false,
            kept_dirty: true,
            commit_serial: 0,
            content_gen: 1,
            pending_ack: None,
            desired_cells: (DEFAULT_COLS, DEFAULT_ROWS),
            last_sent_cells: (DEFAULT_COLS, DEFAULT_ROWS),
            scroll_accum: 0.0,
            focused: false,
            mouse_pressed: None,
            unregistered: false,
            registered_emitted: false,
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

    /// Shows `session` in this window, in place, and asks for the window's size.
    pub fn attach(&mut self, session: TerminalSession) {
        self.unborn = None;
        // The next poll commits the live screen and reports a title change.
        self.backend = TerminalBackend::Live(Box::new(session));
        self.closing = false;
        self.kept_dirty = false;
        self.last_screen_gen = u64::MAX;
        self.last_sent_cells = (0, 0);
        self.send_size(self.focused);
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
        self.closing = false;
        self.label_kept_screen(why);
        self.mouse_pressed = None;
    }

    /// Termd was asked to kill this terminal (`true`): the last screen stays and says so. It
    /// refused (`false`): the window is as it was.
    pub fn set_closing(&mut self, closing: bool) {
        self.closing = closing;
        match &self.backend {
            _ if closing => self.label_kept_screen("Closing."),
            TerminalBackend::Waiting { why } => self.label_kept_screen(&why.clone()),
            TerminalBackend::Live(_) => self.last_screen_gen = u64::MAX,
        }
    }

    fn label_kept_screen(&mut self, why: &str) {
        self.cached_screen = Arc::new(with_status_line(&self.kept_base, why));
        self.kept_dirty = true;
    }

    #[must_use]
    pub fn cell_size(&self) -> (f32, f32) {
        self.cell_size
    }

    #[must_use]
    pub fn is_live(&self) -> bool {
        matches!(self.backend, TerminalBackend::Live(_))
    }

    /// Why it is waiting, while it is.
    #[must_use]
    pub fn waiting_why(&self) -> Option<&str> {
        match &self.backend {
            TerminalBackend::Waiting { why } => Some(why),
            TerminalBackend::Live(_) => None,
        }
    }

    /// The namespace this terminal lives in.
    #[must_use]
    pub fn target(&self) -> &Target {
        &self.target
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

    /// Sends the window's size to termd, per role: an owner resizes; an attacher takes a
    /// transient lease only when focused or resizing, so passive adoption never steals another
    /// client's size; a watcher never resizes.
    fn send_size(&mut self, active: bool) {
        let (cols, rows) = self.desired_cells;
        if (cols, rows) == self.last_sent_cells {
            return;
        }
        if let TerminalBackend::Live(session) = &mut self.backend {
            match session.role() {
                Role::Own => {
                    session.send_resize(cols, rows);
                    self.last_sent_cells = (cols, rows);
                }
                Role::Attach if active => {
                    session.send_take_and_resize(cols, rows);
                    self.last_sent_cells = (cols, rows);
                }
                Role::Attach | Role::Watch => {}
            }
        }
    }

    fn commit(&mut self, out: &mut Vec<SurfaceMessage>) {
        let committed = (
            f32::from(self.cached_screen.cols) * self.cell_size.0,
            f32::from(self.cached_screen.rows) * self.cell_size.1,
        );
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

    fn px_to_cell(&self, x: f32, y: f32) -> (f64, f64) {
        let col = (f64::from(x.max(0.0)) / f64::from(self.cell_size.0.max(1.0))).floor();
        let row = (f64::from(y.max(0.0)) / f64::from(self.cell_size.1.max(1.0))).floor();
        (col, row)
    }

    fn handle_input(&mut self, event: SurfaceInput) {
        let (col_px, row_px) = match &event {
            SurfaceInput::PointerMotion { x, y }
            | SurfaceInput::PointerButton { x, y, .. }
            | SurfaceInput::Scroll { x, y, .. } => self.px_to_cell(*x, *y),
            _ => (0.0, 0.0),
        };

        match &mut self.backend {
            TerminalBackend::Live(session) => match event {
                SurfaceInput::Key {
                    key,
                    code,
                    text,
                    pressed,
                    mods,
                } => {
                    // termd's key op names keys as the web does: `code` is the physical key,
                    // `key` the logical one (kept on release, so Ctrl+<punct> and key-up
                    // events stay exact).
                    let wire_key = Key {
                        handle: session.handle(),
                        code: wire_key_code(code.as_deref(), &key),
                        key,
                        mods: wire_mod_names(mods),
                        text: if pressed {
                            text.unwrap_or_default()
                        } else {
                            String::new()
                        },
                        action: Some(if pressed {
                            KeyAction::Press
                        } else {
                            KeyAction::Release
                        }),
                        option_as_alt: OptionAsAlt::Auto,
                    };
                    session.send_key(wire_key);
                }
                SurfaceInput::Paste(text) => {
                    session.send_paste(text);
                }
                SurfaceInput::PointerButton {
                    button, pressed, ..
                } => {
                    self.mouse_pressed = if pressed { Some(button) } else { None };
                    if session.modes().mouse != MouseTracking::Off {
                        session.send_mouse(Mouse {
                            handle: session.handle(),
                            action: if pressed {
                                MouseAction::Press
                            } else {
                                MouseAction::Release
                            },
                            button: wire_mouse_button(button),
                            col: col_px,
                            row: row_px,
                            mods: Vec::new(),
                        });
                    }
                }
                SurfaceInput::PointerMotion { .. } => {
                    let tracking = session.modes().mouse;
                    let should_report = match tracking {
                        MouseTracking::Any => true,
                        MouseTracking::Button => self.mouse_pressed.is_some(),
                        _ => false,
                    };
                    if should_report {
                        let button = self
                            .mouse_pressed
                            .map_or(WireMouseButton::None, wire_mouse_button);
                        session.send_mouse(Mouse {
                            handle: session.handle(),
                            action: MouseAction::Move,
                            button,
                            col: col_px,
                            row: row_px,
                            mods: Vec::new(),
                        });
                    }
                }
                SurfaceInput::PointerLeave => {
                    self.mouse_pressed = None;
                    self.scroll_accum = 0.0;
                }
                SurfaceInput::Scroll { dy, .. } => {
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
                    if session.modes().alt_screen || session.modes().mouse != MouseTracking::Off {
                        let button = if lines > 0 {
                            WireMouseButton::WheelUp
                        } else {
                            WireMouseButton::WheelDown
                        };
                        for _ in 0..lines.unsigned_abs().min(32) {
                            session.send_mouse(Mouse {
                                handle: session.handle(),
                                action: MouseAction::Press,
                                button,
                                col: col_px,
                                row: row_px,
                                mods: Vec::new(),
                            });
                        }
                    } else {
                        session.send_view(View::Delta(i64::from(lines)));
                    }
                }
            },
            TerminalBackend::Waiting { .. } => {
                if matches!(event, SurfaceInput::PointerLeave) {
                    self.mouse_pressed = None;
                }
            }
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
        match &mut self.backend {
            TerminalBackend::Live(session) => {
                let _pumped = session.pump();
                for refusal in session.take_refusals() {
                    log::info!(
                        "glyph-host: terminal {:?} resize/lease refused ({}): {}",
                        session.id(),
                        refusal.code,
                        refusal.message
                    );
                }
                for notice in session.take_notices() {
                    log::debug!("glyph-host: terminal {:?} notice: {notice}", session.id());
                }

                let live_title = session.title();
                if !live_title.trim().is_empty() && live_title != self.meta.title {
                    self.meta.title = live_title.to_owned();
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
                let gen = session.screen().generation;
                if !kept && lost.is_none() && gen != self.last_screen_gen {
                    self.cached_screen = Arc::new(session.screen().clone());
                    self.kept_base = Arc::clone(&self.cached_screen);
                    self.last_screen_gen = gen;
                    fresh = true;
                }
            }
            TerminalBackend::Waiting { .. } => {}
        }
        // A lost connection shows its kept screen, saying why, on this same tick.
        if let Some(why) = &lost {
            self.wait(why);
        }
        let dirty = if kept || lost.is_some() {
            std::mem::take(&mut self.kept_dirty)
        } else {
            fresh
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
                let (cols, rows) =
                    configure_to_cells(configure.width, configure.height, self.cell_size);
                self.pending_ack = Some(configure.serial);
                self.desired_cells = (cols, rows);

                self.send_size(configure.flags.focused || configure.flags.resizing || self.focused);
            }
            CompositorMessage::Visibility { visible, .. } => {
                if let TerminalBackend::Live(session) = &self.backend {
                    session.set_visible(visible);
                }
            }
            CompositorMessage::Focus { focused, .. } => {
                self.focused = focused;
                if focused {
                    self.send_size(true);
                }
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
    let cells = screen.row_mut(row);
    for cell in cells.iter_mut() {
        *cell = Cell::BLANK;
    }
    for (col, ch) in text.chars().take(cols).enumerate() {
        cells[col] = Cell {
            content: ch as u32,
            fg,
            bg: 0,
            ul: 0,
            attrs: 0,
            width: 1,
            _pad: 0,
        };
    }
    screen.touch_row(row);
}

/// `screen` with [`plain_why`] wrapped onto its bottom rows, dimmed, and the cursor hidden.
fn with_status_line(screen: &Screen, why: &str) -> Screen {
    let mut out = screen.clone();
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

/// `text` broken at spaces into lines of at most `cols` characters (a longer word is cut).
fn wrap_words(text: &str, cols: usize) -> Vec<String> {
    let cols = cols.max(1);
    let mut lines: Vec<String> = Vec::new();
    let mut line = String::new();
    for word in text.split_whitespace() {
        let mut word: Vec<char> = word.chars().collect();
        let len = line.chars().count();
        if len > 0 && len + 1 + word.len() <= cols {
            line.push(' ');
            line.extend(&word);
            continue;
        }
        if len > 0 {
            lines.push(std::mem::take(&mut line));
        }
        while word.len() > cols {
            lines.push(word.drain(..cols).collect());
        }
        line = word.into_iter().collect();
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
}
