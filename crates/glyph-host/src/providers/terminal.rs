//! Live `g3d-termd` terminal [`SurfaceProvider`] backed by `term-session` + `termd-client`,
//! with graceful offline fallback when `g3d-termd` is not running.

use std::collections::BTreeMap;
use std::sync::Arc;

use glyph_port::{
    CompositorMessage, ContentKind, Modifiers, MouseButton, SurfaceInput, SurfaceMessage,
    SurfaceMeta, SurfaceProvider,
};
use glyph_wm::{ConfigureSerial, SizeConstraints, SurfaceId};
use term_cells::{rgb, Cell, MouseTracking, Screen};
use term_session::{
    HubOptions, Key, KeyAction, Mouse, MouseAction, MouseButton as WireMouseButton, OptionAsAlt,
    Role, SessionHub, SpawnOptions, Target, TerminalSession, View,
};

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
/// unsetting `DISPLAY` and `WAYLAND_SOCKET` (`None`) so apps launched from a Stage terminal
/// never escape to an outer X11 or Wayland session.
#[must_use]
pub fn nested_wayland_terminal_env(
    wayland_display: &str,
    runtime_dir: Option<&std::path::Path>,
) -> BTreeMap<String, Option<String>> {
    let mut env: BTreeMap<String, Option<String>> = [
        ("WAYLAND_DISPLAY", Some(wayland_display.to_owned())),
        ("QT_QPA_PLATFORM", Some("wayland".to_owned())),
        ("GDK_BACKEND", Some("wayland".to_owned())),
        ("MOZ_ENABLE_WAYLAND", Some("1".to_owned())),
        ("SDL_VIDEODRIVER", Some("wayland".to_owned())),
        ("WINIT_UNIX_BACKEND", Some("wayland".to_owned())),
        ("ELECTRON_OZONE_PLATFORM_HINT", Some("wayland".to_owned())),
        ("DISPLAY", None),
        ("WAYLAND_SOCKET", None),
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

/// Manages a connection to a `g3d-termd` namespace, discovering live terminals and spawning new ones.
pub struct TerminalHub {
    namespace: String,
    hub: Option<SessionHub>,
    next_spawn_idx: u64,
    cell_size: (f32, f32),
    spawn_env: BTreeMap<String, String>,
    spawn_env_overrides: BTreeMap<String, Option<String>>,
}

impl TerminalHub {
    /// Attempt to connect to `g3d-termd` namespace `namespace`.
    ///
    /// Never panics if `g3d-termd` is unavailable: logs an informational message and stays in
    /// offline fallback mode so the host boots cleanly.
    pub fn connect(namespace: impl Into<String>, wake: Arc<dyn Fn() + Send + Sync>) -> Self {
        let namespace = namespace.into();
        let opts = HubOptions {
            client_name: "glyph-host-stage".to_owned(),
            ..HubOptions::default()
        };
        let hub = match SessionHub::open_with(&Target::Namespace(namespace.clone()), opts, wake) {
            Ok(hub) => {
                log::info!("glyph-host: connected to g3d-termd namespace {namespace:?}");
                Some(hub)
            }
            Err(err) => {
                log::info!(
                    "glyph-host: g3d-termd namespace {namespace:?} unavailable ({err}); \
                     continuing with local fallback terminal screen"
                );
                None
            }
        };
        Self {
            namespace,
            hub,
            next_spawn_idx: 1,
            cell_size: DEFAULT_CELL_SIZE,
            spawn_env: BTreeMap::new(),
            spawn_env_overrides: BTreeMap::new(),
        }
    }

    /// Create an explicitly disconnected hub (useful for tests and headless fallback).
    #[must_use]
    pub fn offline(namespace: impl Into<String>) -> Self {
        Self {
            namespace: namespace.into(),
            hub: None,
            next_spawn_idx: 1,
            cell_size: DEFAULT_CELL_SIZE,
            spawn_env: BTreeMap::new(),
            spawn_env_overrides: BTreeMap::new(),
        }
    }

    #[must_use]
    pub fn is_connected(&self) -> bool {
        self.hub.is_some()
    }

    #[must_use]
    pub fn namespace(&self) -> &str {
        &self.namespace
    }

    /// Discover and adopt live terminals in `self.namespace`, or spawn one initial shell if the
    /// namespace is empty. When `g3d-termd` is unavailable, returns one offline demo/status surface.
    pub fn discover_or_spawn_initial(
        &mut self,
        alloc_surface: &mut impl FnMut() -> SurfaceId,
    ) -> Vec<TerminalProvider> {
        let Some(hub) = self.hub.as_ref() else {
            let sid = alloc_surface();
            return vec![TerminalProvider::offline_demo(
                sid,
                format!("stage-demo ({})", self.namespace),
                &self.namespace,
                DEFAULT_COLS,
                DEFAULT_ROWS,
                self.cell_size,
            )];
        };

        let listed = match hub.list() {
            Ok(list) => list,
            Err(err) => {
                log::warn!(
                    "glyph-host: failed listing g3d-termd namespace {:?}: {err}",
                    self.namespace
                );
                let sid = alloc_surface();
                return vec![TerminalProvider::offline_demo(
                    sid,
                    format!("stage-demo ({})", self.namespace),
                    &self.namespace,
                    DEFAULT_COLS,
                    DEFAULT_ROWS,
                    self.cell_size,
                )];
            }
        };

        if listed.is_empty() {
            match self.spawn_terminal(alloc_surface, None, None) {
                Ok(provider) => return vec![provider],
                Err(err) => {
                    log::warn!("glyph-host: failed spawning initial terminal: {err}");
                    let sid = alloc_surface();
                    return vec![TerminalProvider::offline_demo(
                        sid,
                        format!("stage-demo ({})", self.namespace),
                        &self.namespace,
                        DEFAULT_COLS,
                        DEFAULT_ROWS,
                        self.cell_size,
                    )];
                }
            }
        }

        let mut sorted = listed;
        sorted.sort_by(|a, b| a.id.cmp(&b.id));
        let mut adopted = Vec::with_capacity(sorted.len());
        for info in sorted {
            // Attach non-destructively (`Role::Attach`) first when another client may own the
            // terminal, falling back cleanly without crashing if ownership is contested.
            let attach_res = hub
                .attach_with_role(&info.id, Role::Attach, None, 0)
                .or_else(|_| hub.attach_with_role(&info.id, Role::Watch, None, 0));
            match attach_res {
                Ok(session) => {
                    let sid = alloc_surface();
                    adopted.push(TerminalProvider::from_session(
                        sid,
                        session,
                        None,
                        self.cell_size,
                    ));
                }
                Err(err) => {
                    log::warn!("glyph-host: skipping terminal {:?}: {err}", info.id);
                }
            }
        }

        if adopted.is_empty() {
            let sid = alloc_surface();
            adopted.push(TerminalProvider::offline_demo(
                sid,
                format!("stage-demo ({})", self.namespace),
                &self.namespace,
                DEFAULT_COLS,
                DEFAULT_ROWS,
                self.cell_size,
            ));
        }

        adopted
    }

    /// Variables set in every terminal this hub spawns from now on (e.g. `WAYLAND_DISPLAY`
    /// of the nested compositor, so GUI apps started in a stage terminal open in the stage).
    pub fn set_spawn_env(&mut self, env: BTreeMap<String, String>) {
        self.spawn_env_overrides = env
            .iter()
            .map(|(k, v)| (k.clone(), Some(v.clone())))
            .collect();
        self.spawn_env = env;
    }

    /// Environment overrides applied to every terminal this hub spawns (`Some(v)` sets the
    /// variable; `None` explicitly unsets it in `g3d-termd`).
    pub fn set_spawn_env_overrides(&mut self, env: BTreeMap<String, Option<String>>) {
        self.spawn_env = env
            .iter()
            .filter_map(|(k, v)| v.as_ref().map(|val| (k.clone(), val.clone())))
            .collect();
        self.spawn_env_overrides = env;
    }

    /// Explicitly unset `key` (`None` override) in every terminal this hub spawns.
    pub fn unset_spawn_env(&mut self, key: impl Into<String>) {
        let key = key.into();
        self.spawn_env.remove(&key);
        self.spawn_env_overrides.insert(key, None);
    }

    /// Variables currently set (`Some(v)`) for spawned terminals.
    #[must_use]
    pub fn spawn_env(&self) -> &BTreeMap<String, String> {
        &self.spawn_env
    }

    /// Full environment override map (`Some(v)` sets, `None` unsets) for spawned terminals.
    #[must_use]
    pub fn spawn_env_overrides(&self) -> &BTreeMap<String, Option<String>> {
        &self.spawn_env_overrides
    }

    /// Spawn options for a new terminal: `command` (or the login shell) plus the spawn env.
    #[must_use]
    pub fn spawn_options(&self, id: String, command: Option<Vec<String>>) -> SpawnOptions {
        let mut opts = SpawnOptions::shell(id, DEFAULT_COLS, DEFAULT_ROWS);
        opts.argv = command.filter(|argv| !argv.is_empty());
        if !self.spawn_env_overrides.is_empty() {
            opts.env = Some(self.spawn_env_overrides.clone());
        }
        opts
    }

    /// Spawn a new terminal in `g3d-termd` (or a local demo terminal when offline).
    pub fn spawn_terminal(
        &mut self,
        alloc_surface: &mut impl FnMut() -> SurfaceId,
        title: Option<String>,
        command: Option<Vec<String>>,
    ) -> Result<TerminalProvider, String> {
        let idx = self.next_spawn_idx;
        self.next_spawn_idx += 1;
        let term_id = format!("stage-{}-{idx}", std::process::id());
        let sid = alloc_surface();

        let Some(hub) = self.hub.as_ref() else {
            let label = title.unwrap_or_else(|| format!("demo-{idx} (offline)"));
            return Ok(TerminalProvider::offline_demo(
                sid,
                label,
                &self.namespace,
                DEFAULT_COLS,
                DEFAULT_ROWS,
                self.cell_size,
            ));
        };

        let opts = self.spawn_options(term_id, command);
        let session = hub
            .spawn(&opts)
            .map_err(|e| format!("g3d-termd spawn failed: {e}"))?;
        Ok(TerminalProvider::from_session(
            sid,
            session,
            title,
            self.cell_size,
        ))
    }
}

enum TerminalBackend {
    Live(Box<TerminalSession>),
    OfflineDemo {
        namespace: String,
        screen: Box<Screen>,
        input_line: String,
        dirty: bool,
    },
}

/// Terminal surface provider implementing [`glyph_port::SurfaceProvider`].
pub struct TerminalProvider {
    surface_id: SurfaceId,
    meta: SurfaceMeta,
    cell_size: (f32, f32),
    backend: TerminalBackend,
    cached_screen: Arc<Screen>,
    last_screen_gen: u64,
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
    /// Wrap an already-attached live [`TerminalSession`].
    #[must_use]
    pub fn from_session(
        surface_id: SurfaceId,
        session: TerminalSession,
        explicit_title: Option<String>,
        cell_size: (f32, f32),
    ) -> Self {
        let title = explicit_title
            .filter(|t| !t.trim().is_empty())
            .or_else(|| {
                let t = session.title();
                (!t.trim().is_empty()).then(|| t.to_owned())
            })
            .unwrap_or_else(|| session.id().to_owned());
        let snap = session.screen().clone();
        let initial_cells = (snap.cols.max(MIN_COLS), snap.rows.max(MIN_ROWS));
        let gen = snap.generation;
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
            backend: TerminalBackend::Live(Box::new(session)),
            cached_screen: Arc::new(snap),
            last_screen_gen: gen,
            commit_serial: 0,
            content_gen: 1,
            pending_ack: None,
            desired_cells: initial_cells,
            last_sent_cells: initial_cells,
            scroll_accum: 0.0,
            focused: false,
            mouse_pressed: None,
            unregistered: false,
            registered_emitted: false,
        }
    }

    /// Create a local fallback status/demo terminal when `g3d-termd` is not running.
    #[must_use]
    pub fn offline_demo(
        surface_id: SurfaceId,
        title: impl Into<String>,
        namespace: &str,
        cols: u16,
        rows: u16,
        cell_size: (f32, f32),
    ) -> Self {
        let cols = cols.max(MIN_COLS);
        let rows = rows.max(MIN_ROWS);
        let mut screen = Screen::new(cols, rows);
        paint_offline_demo_screen(&mut screen, namespace, "");
        let gen = screen.generation;
        let cached = Arc::new(screen.clone());
        let meta = SurfaceMeta {
            title: title.into(),
            app_id: "glyph.terminal.offline".to_owned(),
            kind: ContentKind::CellGrid,
            constraints: terminal_constraints(cell_size),
            initial_depth: 0.0,
            takes_key_focus: true,
        };
        Self {
            surface_id,
            meta,
            cell_size,
            backend: TerminalBackend::OfflineDemo {
                namespace: namespace.to_owned(),
                screen: Box::new(screen),
                input_line: String::new(),
                dirty: true,
            },
            cached_screen: cached,
            last_screen_gen: gen,
            commit_serial: 0,
            content_gen: 1,
            pending_ack: None,
            desired_cells: (cols, rows),
            last_sent_cells: (cols, rows),
            scroll_accum: 0.0,
            focused: false,
            mouse_pressed: None,
            unregistered: false,
            registered_emitted: false,
        }
    }

    #[must_use]
    pub fn cell_size(&self) -> (f32, f32) {
        self.cell_size
    }

    #[must_use]
    pub fn is_live(&self) -> bool {
        matches!(self.backend, TerminalBackend::Live(_))
    }

    /// Persistent `g3d-termd` session identifier when attached to a live daemon session.
    #[must_use]
    pub fn termd_id(&self) -> Option<&str> {
        match &self.backend {
            TerminalBackend::Live(session) => Some(session.id()),
            TerminalBackend::OfflineDemo { .. } => None,
        }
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
            TerminalBackend::OfflineDemo {
                namespace,
                screen,
                input_line,
                dirty,
            } => match event {
                SurfaceInput::Key {
                    key,
                    text,
                    pressed: true,
                    ..
                } => {
                    if key == "Backspace" {
                        input_line.pop();
                    } else if key == "Enter" {
                        input_line.clear();
                    } else if let Some(t) = text {
                        for ch in t.chars() {
                            if !ch.is_control() && input_line.len() < 120 {
                                input_line.push(ch);
                            }
                        }
                    }
                    paint_offline_demo_screen(screen, namespace, input_line);
                    *dirty = true;
                }
                SurfaceInput::Paste(text) => {
                    for ch in text.chars() {
                        if !ch.is_control() && input_line.len() < 120 {
                            input_line.push(ch);
                        }
                    }
                    paint_offline_demo_screen(screen, namespace, input_line);
                    *dirty = true;
                }
                SurfaceInput::PointerLeave => {
                    self.mouse_pressed = None;
                }
                _ => {}
            },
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

                let gen = session.screen().generation;
                if gen != self.last_screen_gen || self.pending_ack.is_some() {
                    let screen_clone = session.screen().clone();
                    let committed = (
                        f32::from(screen_clone.cols) * self.cell_size.0,
                        f32::from(screen_clone.rows) * self.cell_size.1,
                    );
                    self.cached_screen = Arc::new(screen_clone);
                    self.last_screen_gen = gen;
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

                if session.is_closed() && !self.unregistered {
                    self.unregistered = true;
                    out.push(SurfaceMessage::Unregister {
                        surface: self.surface_id,
                    });
                }
            }
            TerminalBackend::OfflineDemo { screen, dirty, .. } => {
                if *dirty || self.pending_ack.is_some() {
                    *dirty = false;
                    let committed = (
                        f32::from(screen.cols) * self.cell_size.0,
                        f32::from(screen.rows) * self.cell_size.1,
                    );
                    self.cached_screen = Arc::new((**screen).clone());
                    self.last_screen_gen = screen.generation;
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
            }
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

                if (cols, rows) != self.last_sent_cells {
                    match &mut self.backend {
                        TerminalBackend::Live(session) => match session.role() {
                            Role::Own => {
                                session.send_resize(cols, rows);
                                self.last_sent_cells = (cols, rows);
                            }
                            Role::Attach => {
                                // Negotiate transient resize lease only when focused or actively
                                // resizing so passive adoption never steals another client's size.
                                if configure.flags.focused
                                    || configure.flags.resizing
                                    || self.focused
                                {
                                    session.send_take_and_resize(cols, rows);
                                    self.last_sent_cells = (cols, rows);
                                }
                            }
                            Role::Watch => {}
                        },
                        TerminalBackend::OfflineDemo {
                            namespace,
                            screen,
                            input_line,
                            dirty,
                        } => {
                            screen.resize(cols, rows);
                            paint_offline_demo_screen(screen, namespace, input_line);
                            *dirty = true;
                            self.last_sent_cells = (cols, rows);
                        }
                    }
                }
            }
            CompositorMessage::Visibility { visible, .. } => {
                if let TerminalBackend::Live(session) = &self.backend {
                    session.set_visible(visible);
                }
            }
            CompositorMessage::Focus { focused, .. } => {
                self.focused = focused;
                if focused && self.desired_cells != self.last_sent_cells {
                    if let TerminalBackend::Live(session) = &mut self.backend {
                        if matches!(session.role(), Role::Attach) {
                            let (cols, rows) = self.desired_cells;
                            session.send_take_and_resize(cols, rows);
                            self.last_sent_cells = (cols, rows);
                        }
                    }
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

fn paint_offline_demo_screen(screen: &mut Screen, namespace: &str, input_line: &str) {
    let title_fg = rgb(0x7a, 0xc7, 0xff);
    let body_fg = rgb(0xd8, 0xde, 0xe9);
    let muted_fg = rgb(0x88, 0x94, 0xa8);

    for r in 0..screen.rows {
        write_screen_line(screen, r, "", body_fg);
    }

    let lines = [
        (
            0,
            "glyph-host stage — local fallback terminal".to_owned(),
            title_fg,
        ),
        (
            1,
            format!("g3d-termd namespace '{namespace}' not running (booted cleanly offline)"),
            muted_fg,
        ),
        (
            3,
            "Bindings: Super+Arrow focus | Super+Shift+Arrow move | Super+O overview".to_owned(),
            body_fg,
        ),
        (
            4,
            "          Super+P / Super+3 Ortho<->3D | Super+N terminal | Super+B 3D Repo"
                .to_owned(),
            body_fg,
        ),
        (
            5,
            "          Alt+Drag orbit 3D | Super+0 reset camera | Super+W close".to_owned(),
            body_fg,
        ),
        (7, format!("demo> {input_line}"), title_fg),
    ];

    for (row, text, fg) in lines {
        write_screen_line(screen, row, &text, fg);
    }
    screen.cursor.col =
        (6 + input_line.chars().count()).min(usize::from(screen.cols.saturating_sub(1))) as u16;
    screen.cursor.row = 7.min(screen.rows.saturating_sub(1));
    screen.cursor.visible = true;
}

#[cfg(test)]
mod tests {
    use glyph_wm::{ConfigureSerial, WindowConfigure, WindowStateFlags};

    use super::*;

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
    fn offline_terminal_provider_handles_configure_commit_and_input() {
        let mut hub = TerminalHub::offline("nonexistent-stage-test-ns");
        assert!(!hub.is_connected());

        let mut next_id = 1u64;
        let mut providers = hub.discover_or_spawn_initial(&mut || {
            let id = SurfaceId(next_id);
            next_id += 1;
            id
        });
        assert_eq!(providers.len(), 1);
        let p = &mut providers[0];
        assert!(!p.is_live());
        assert_eq!(p.meta().kind, ContentKind::CellGrid);
        assert_eq!(p.meta().constraints.step_x, Some(DEFAULT_CELL_SIZE.0));
        assert_eq!(p.meta().constraints.step_y, Some(DEFAULT_CELL_SIZE.1));

        let initial_msgs = p.poll(0.016);
        assert!(initial_msgs
            .iter()
            .any(|m| matches!(m, SurfaceMessage::Register { .. })));
        assert!(initial_msgs
            .iter()
            .any(|m| matches!(m, SurfaceMessage::Commit { .. })));

        // Configure to 90x25 cells
        p.handle_message(CompositorMessage::Configure {
            surface: p.surface_id(),
            configure: WindowConfigure {
                serial: ConfigureSerial(4),
                width: 90.0 * DEFAULT_CELL_SIZE.0,
                height: 25.0 * DEFAULT_CELL_SIZE.1,
                depth: 0.0,
                flags: WindowStateFlags::default(),
            },
        });
        let after_cfg = p.poll(0.016);
        assert!(after_cfg.iter().any(|m| matches!(
            m,
            SurfaceMessage::Commit {
                ack_configure: Some(ConfigureSerial(4)),
                committed_size,
                ..
            } if (*committed_size == (90.0 * DEFAULT_CELL_SIZE.0, 25.0 * DEFAULT_CELL_SIZE.1))
        )));

        let screen = p.cell_screen().expect("cell screen");
        assert_eq!((screen.cols, screen.rows), (90, 25));

        // Typing into offline demo updates screen cleanly.
        p.handle_message(CompositorMessage::Input {
            surface: p.surface_id(),
            event: SurfaceInput::Key {
                key: "KeyH".to_owned(),
                code: Some("KeyH".to_owned()),
                text: Some("h".to_owned()),
                pressed: true,
                mods: Modifiers::default(),
            },
        });
        let after_key = p.poll(0.016);
        assert!(after_key
            .iter()
            .any(|m| matches!(m, SurfaceMessage::Commit { .. })));
    }

    #[test]
    fn wire_key_code_prefers_physical_code() {
        assert_eq!(wire_key_code(Some("BracketLeft"), "["), "BracketLeft");
        assert_eq!(wire_key_code(None, "Enter"), "Enter");
        assert_eq!(wire_key_code(Some(""), "Tab"), "Tab");
    }

    #[test]
    fn spawn_options_carry_spawn_env() {
        let mut hub = TerminalHub::offline("ns");
        let bare = hub.spawn_options("t1".to_owned(), None);
        assert!(bare.env.is_none());
        let mut env = BTreeMap::new();
        env.insert("WAYLAND_DISPLAY".to_owned(), "glyph-stage-1".to_owned());
        hub.set_spawn_env(env);
        assert_eq!(
            hub.spawn_env().get("WAYLAND_DISPLAY").map(String::as_str),
            Some("glyph-stage-1")
        );
        let opts = hub.spawn_options("t2".to_owned(), Some(vec!["htop".to_owned()]));
        assert_eq!(opts.argv, Some(vec!["htop".to_owned()]));
        assert_eq!(
            opts.env.expect("env")["WAYLAND_DISPLAY"],
            Some("glyph-stage-1".to_owned())
        );
    }

    #[test]
    fn spawn_env_overrides_and_unset_propagate_none_into_spawn_options() {
        let mut hub = TerminalHub::offline("ns");
        let mut base = BTreeMap::new();
        base.insert("WAYLAND_DISPLAY".to_owned(), "glyph-stage-9".to_owned());
        base.insert("DISPLAY".to_owned(), ":0".to_owned());
        hub.set_spawn_env(base);
        hub.unset_spawn_env("DISPLAY");
        hub.unset_spawn_env("WAYLAND_SOCKET");

        assert!(!hub.spawn_env().contains_key("DISPLAY"));
        assert_eq!(
            hub.spawn_env_overrides().get("DISPLAY"),
            Some(&None),
            "unset key must stay in overrides as None"
        );
        assert_eq!(hub.spawn_env_overrides().get("WAYLAND_SOCKET"), Some(&None));
        let opts = hub.spawn_options("t3".to_owned(), None);
        let env = opts.env.expect("spawn env overrides");
        assert_eq!(
            env.get("WAYLAND_DISPLAY"),
            Some(&Some("glyph-stage-9".to_owned()))
        );
        assert_eq!(env.get("DISPLAY"), Some(&None));
        assert_eq!(env.get("WAYLAND_SOCKET"), Some(&None));

        // Direct set_spawn_env_overrides replaces the entire map cleanly.
        let overrides = nested_wayland_terminal_env("glyph-stage-2", None);
        hub.set_spawn_env_overrides(overrides.clone());
        assert_eq!(hub.spawn_env_overrides(), &overrides);
        assert!(!hub.spawn_env().contains_key("DISPLAY"));
        assert!(!hub.spawn_env().contains_key("WAYLAND_SOCKET"));
        assert_eq!(
            hub.spawn_env().get("WAYLAND_DISPLAY").map(String::as_str),
            Some("glyph-stage-2")
        );
        let opts2 = hub.spawn_options("t4".to_owned(), None);
        assert_eq!(opts2.env, Some(overrides));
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
        assert_eq!(env_no_rt.get("DISPLAY"), Some(&None));
        assert_eq!(env_no_rt.get("WAYLAND_SOCKET"), Some(&None));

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
}
