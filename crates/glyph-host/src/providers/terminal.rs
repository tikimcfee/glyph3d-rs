//! The terminal window ([`TerminalProvider`]): a `term-session` terminal shown as a cell grid,
//! which waits in place, keeping its last screen, while its namespace is down. Connections
//! belong to the app's `TerminalDirectory`; sibling submodules hold the pure helpers around them:
//! key mapping and latency (`input`), pointer selection and clipboard (`selection`), cell sizing
//! and durable resize policy (`sizing`), spawn options and remote destinations (`spawn`, reached
//! through the bus's `stream.sock`, never `ssh`), `SurfaceProvider` integration (`surface`), and
//! screen/status/link utilities (`screen_util`).

mod input;
mod screen_util;
mod selection;
mod sizing;
mod spawn;
mod surface;
#[cfg(test)]
mod tests_helpers;
#[cfg(test)]
mod tests_input;
#[cfg(test)]
mod tests_sizing;

use std::sync::Arc;
use std::time::Instant;

use glyph_port::{ContentKind, SurfaceMeta};
use glyph_wm::{ConfigureSerial, SurfaceId};
use term_cells::Screen;
#[cfg(test)]
use term_session::TakeOptions;
use term_session::{
    Key, KeyAction, Mouse, OptionAsAlt, Role, SpawnOptions, Target, TerminalSession, View,
};

use self::input::{is_modifier_key_name, PresentLatencyTracker};
use self::screen_util::{shown_title, with_status_line};
use self::selection::{PointerInputState, SelectionClipboardState};
use self::sizing::{
    AttachResizeTrigger, TerminalSizing, DEFAULT_COLS, DEFAULT_ROWS, MAX_COLS, MAX_ROWS,
    MIN_ZOOMED_COLS, MIN_ZOOMED_ROWS,
};
use crate::links::{local_machine_hostname, LinkOrigin, ResolvedTerminalLink};
use crate::live_config::TerminalConfig;

#[cfg(test)]
pub(crate) use self::input::{macos_legacy_key_action, MacosLegacyKeyAction};
#[cfg(test)]
pub use self::input::{wire_key_code, wire_mod_names};
pub use self::screen_util::resolve_screen_link_at_cell;
#[cfg(test)]
pub(crate) use self::sizing::attach_take_options;
pub use self::sizing::{
    configure_to_cells, derive_terminal_cell_size, terminal_constraints, DEFAULT_CELL_SIZE,
    DEFAULT_FONT_ASPECT, MAX_TERMINAL_CELL_HEIGHT, MIN_TERMINAL_CELL_HEIGHT, TERMINAL_ZOOM_STEP_PX,
};
#[cfg(test)]
pub use self::spawn::DEFAULT_REMOTE_NAMESPACE;
pub use self::spawn::{
    nested_wayland_terminal_env, parse_remote_tty_target, resolve_bus_stream_socket,
    select_boot_terminals, stage_terminal_env, TerminalSpawner,
};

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
    sizing: TerminalSizing,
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
    focused: bool,
    pointer: PointerInputState,
    config: TerminalConfig,
    active_option_as_alt: OptionAsAlt,
    selection: SelectionClipboardState,
    unregistered: bool,
    registered_emitted: bool,
    /// Last visibility state sent to the live backend (used by `StageApp::sync_terminal_visibility`
    /// to keep `Op::Suspend` dispatch strictly idempotent).
    last_visible_sent: Option<bool>,
    /// Last `pace_hz` established on the live backend via `Subscribe.pace_hz` or `Op::SetPace`
    /// (used by `StageApp::sync_terminal_pace_hz` to avoid duplicate RPCs).
    last_pace_hz_sent: Option<u16>,
    latency: PresentLatencyTracker,
    #[cfg(test)]
    pending_test_meta: Option<(Option<String>, Option<bool>)>,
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
            sizing: TerminalSizing::new(cell_size),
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
            focused: false,
            pointer: PointerInputState::new(),
            config: TerminalConfig::default(),
            active_option_as_alt: OptionAsAlt::Auto,
            selection: SelectionClipboardState::new(),
            unregistered: false,
            registered_emitted: false,
            last_visible_sent: None,
            last_pace_hz_sent: None,
            latency: PresentLatencyTracker::new(),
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
        self.sizing.desired_cells = (cols, rows);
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

    /// Shows `session` in this window, in place, and asks for the window's size.
    pub fn attach(&mut self, session: TerminalSession) {
        self.unborn = None;
        // The next poll commits the live screen and reports a title change.
        self.selection
            .on_attach(session.scrollback().offset, session.modes().alt_screen);
        let initial_dims = (session.screen().cols, session.screen().rows);
        let initial_pace_hz = session.pace_hz();
        let already_sized_owner =
            session.role() == Role::Own && initial_dims == self.sizing.desired_cells;
        self.backend = TerminalBackend::Live(Box::new(session));
        // Fresh `SUBSCRIBE` starts unsuspended at `initial_pace_hz`.
        self.last_visible_sent = Some(true);
        self.last_pace_hz_sent = Some(initial_pace_hz);
        self.closing = false;
        self.kept_dirty = false;
        self.last_screen_gen = u64::MAX;
        self.last_screen_id = u64::MAX;
        self.sizing.on_attach(already_sized_owner, initial_dims);
        self.pointer.reset_capture();
        self.clear_pending_latencies();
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
        self.sizing.on_wait();
        self.label_kept_screen(why);
        self.pointer.reset_capture();
        self.selection.on_wait();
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
        term.sizing.desired_cells = (cols, rows);
        term.sizing.last_sent_cells = (cols, rows);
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

    #[cfg(test)]
    pub(crate) fn push_meta_update_for_test(
        &mut self,
        title: Option<String>,
        urgent: Option<bool>,
    ) {
        self.pending_test_meta = Some((title, urgent));
    }

    pub(super) fn backend_modes(&self) -> term_cells::Modes {
        match &self.backend {
            TerminalBackend::Live(session) => session.modes(),
            TerminalBackend::Waiting { .. } => term_cells::Modes::default(),
            #[cfg(test)]
            TerminalBackend::Mock { modes, .. } => *modes,
        }
    }

    pub(super) fn backend_handle(&self) -> Option<u32> {
        match &self.backend {
            TerminalBackend::Live(session) => Some(session.handle()),
            TerminalBackend::Waiting { .. } => None,
            #[cfg(test)]
            TerminalBackend::Mock { handle, .. } => Some(*handle),
        }
    }

    pub(super) fn send_wire_key(&mut self, wire_key: Key, now: Instant) {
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
            self.latency.stamp_pending_key(now);
        }
    }

    pub(super) fn send_wire_input(&mut self, bytes: Vec<u8>, now: Instant) {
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
            self.latency.stamp_pending_key(now);
        }
    }

    pub(super) fn send_wire_paste(&mut self, text: String, now: Instant) {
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
            self.latency.stamp_pending_key(now);
        }
    }

    pub(super) fn send_wire_mouse(&mut self, mouse: Mouse) {
        match &mut self.backend {
            TerminalBackend::Live(session) => session.send_mouse(mouse),
            TerminalBackend::Waiting { .. } => {}
            #[cfg(test)]
            TerminalBackend::Mock { sent, .. } => sent.push(MockSent::Mouse(mouse)),
        }
    }

    pub(super) fn send_wire_view(&mut self, view: View) {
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

    #[must_use]
    pub fn is_live(&self) -> bool {
        matches!(self.backend, TerminalBackend::Live(_))
    }

    /// Update the daemon's token-bucket cell pacing rate (`Op::SetPace`, clamped `1..=1000` Hz)
    /// for this terminal's owning output refresh rate. Idempotent when unchanged.
    pub fn set_pace_hz(&mut self, hz: u16) {
        let hz = hz.clamp(term_session::MIN_PACE_HZ, term_session::MAX_PACE_HZ);
        if self.last_pace_hz_sent == Some(hz) {
            return;
        }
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
        let col = (x / self.sizing.cell_size.0.max(1.0)).floor() as i64;
        let row = (y / self.sizing.cell_size.1.max(1.0)).floor() as i64;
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
}
