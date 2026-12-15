//! The wall's window: winit, the wall's rules, the terminals and the renderer,
//! joined.
//!
//! Three things meet here and none of them knows the others:
//!
//! - `wall_core::wall::Wall` holds every rule of the wall (where terminals
//!   sit, focus, groups, splits, gestures, chords, verbs). It takes input as
//!   plain data and answers with effects to carry out and a description of
//!   the frame to draw.
//! - [`Sessions`] holds the terminals: one connection to `g3d-termd` and an
//!   emulator per terminal, giving a screen each.
//! - [`WallRenderer`] draws terminals, shapes and labels.
//!
//! This file translates between them. A winit event becomes a pointer, wheel
//! or key event in logical pixels for the wall; each effect the wall emits
//! becomes a termd request, a clipboard call or a cursor change; each frame
//! the wall describes becomes draw lists. It draws on demand: the event loop
//! sleeps until input arrives, a terminal's reader thread sends [`Wake`], or
//! the wall says something is still moving.

use std::collections::{BTreeMap, HashMap};
use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Instant, SystemTime, UNIX_EPOCH};

use term_cells::Screen;
#[cfg(feature = "egui-ui")]
use wall_core::config::OptionAsAlt;
use wall_core::geom::Point;
use wall_core::input::Mods;
use wall_core::pointer::Buttons;
#[cfg(feature = "egui-ui")]
use wall_core::wall::WallFrame as Described;
use wall_core::wall::{screen_lookup, Wall};
use winit::application::ApplicationHandler;
use winit::event::{ElementState, WindowEvent};
use winit::event_loop::{ActiveEventLoop, ControlFlow, EventLoop, EventLoopProxy};
use winit::keyboard::ModifiersState;
use winit::window::{Window, WindowId};

use glyph_gpu::gpu::GpuContext;

use term_session::Sessions;
use wall_render::renderer::WallRenderer;
#[cfg(feature = "egui-ui")]
use wall_ui::ui::{UiEventOutcome, WallUi};

mod clipboard;
mod control;
mod effects;
mod frame;
mod keyboard;
mod lifecycle;
mod pointer;
mod pump;
mod scripted;

#[cfg(target_os = "linux")]
use clipboard::LinuxPrimaryClipboard;
use frame::RenderIds;
#[cfg(feature = "egui-ui")]
use keyboard::chord_bypasses_panel_input;
use pointer::button_of;
#[cfg(feature = "egui-ui")]
use pointer::pointer_target;
#[cfg(feature = "egui-ui")]
use pointer::PointerTarget;

/// A cell's height in world units. The JS wall's terminals are drawn at
/// scale 2 of a 1.2-unit line, and every gap, pad and grid spacing in the
/// wall's rules is tuned to that, so the native wall keeps the same world.
const WORLD_CELL_HEIGHT: f32 = 2.4;

/// The panel's padding round its cells, in world units (the JS wall's 0.3).
/// A terminal's text inset in world units (the `terminalInset` knob, px at the
/// terminal's own size: a default cell is `FONT_SIZE_DEFAULT` px tall at line
/// height 1, and `WORLD_CELL_HEIGHT` world). It was a fixed 0.3 (~1.75 px)
/// until 2026-11-28.
fn panel_pad(inset_px: f64) -> f32 {
    (inset_px.max(0.0) * f64::from(WORLD_CELL_HEIGHT) / wall_core::config::FONT_SIZE_DEFAULT) as f32
}

/// [`panel_pad`] of `wall`'s knob, or of its default before a wall is open.
fn wall_panel_pad(wall: Option<&Wall>) -> f32 {
    panel_pad(wall.map_or(wall_core::config::TERMINAL_INSET_DEFAULT, |w| {
        w.config().terminal_inset
    }))
}

use crate::wake::Wake;

/// How the window is opened.
pub struct WallOptions {
    pub emoji_sheet: PathBuf,
    /// The termd namespace whose terminals the wall shows. None: no daemon,
    /// one fixed test screen instead.
    pub namespace: Option<String>,
    /// Extra termd namespaces to attach alongside `namespace` (off by default).
    pub extra_namespaces: Vec<String>,
    /// Draw this many frames, one after another, then exit (`--frames`): how
    /// a script checks the window came up and drew.
    pub exit_after: Option<u64>,
    /// Initial layered wall configuration snapshot (`config/defaults.toml` < user `config.toml`
    /// < `launch_config.toml`; `t120`).
    pub initial_config: wall_core::live_config::WallRuntimeConfig,
    /// Which user settings were explicitly pinned by CLI flags for this one run.
    pub cli_overrides: wall_core::live_config::WallCliOverrides,
    /// Configuration files watched via `inotify`/`kqueue` for live reloads.
    pub watch_config_paths: Vec<PathBuf>,
    /// Re-reads and validates the layered configuration files on each watch event.
    pub reload_config: Option<ConfigReloader>,
    /// Builds the agent feeds' options (the host reads its launch config there). Called
    /// once, in `open`, after the first frame is drawn, so that reading stays off the
    /// first paint.
    pub agent_options: AgentOptionsBuilder,
}

/// What [`WallOptions::agent_options`] holds: a one-shot builder of the agent feeds'
/// options, whose error is logged and replaced by the defaults.
pub type AgentOptionsBuilder = Box<dyn FnOnce() -> Result<wall_agents::WallAgentsOptions, String>>;

/// Re-reads and validates the wall's layered configuration files into a fresh
/// [`wall_core::live_config::WallRuntimeConfig`] on live config-file changes (`t120`).
pub type ConfigReloader =
    Box<dyn Fn() -> Result<wall_core::live_config::WallRuntimeConfig, String> + Send>;

/// Where the wall's terminals come from.
enum Terminals {
    /// Connecting/spawning `g3d-termd` off the window thread.
    Connecting,
    Live(Box<Sessions>),
    /// Screens that never change (the test pattern), by id.
    Fixed(BTreeMap<String, Screen>),
}

impl Terminals {
    fn screen(&self, id: &str) -> Option<&Screen> {
        match self {
            Terminals::Connecting => None,
            Terminals::Live(s) => s.screen(id),
            Terminals::Fixed(m) => m.get(id),
        }
    }

    fn scrollback(&self, id: &str) -> Option<wall_render::describe::TerminalScrollback> {
        match self {
            Terminals::Connecting | Terminals::Fixed(_) => None,
            Terminals::Live(s) => {
                s.scrollback(id)
                    .map(|sb| wall_render::describe::TerminalScrollback {
                        offset: sb.offset,
                        max: sb.max,
                        viewing: sb.viewing,
                    })
            }
        }
    }
}

/// What exists once there is a window.
///
/// Field order is drop order, and it matters on Wayland: the egui layer
/// and `linux_primary` (whose clipboard workers borrow `wl_display`) and the
/// surface must go before the window (found on workstation, 2026-11-26: a
/// segfault in `wl_proxy_destroy` at every exit).
struct Gfx {
    #[cfg(feature = "egui-ui")]
    ui: Option<WallUi>,
    #[cfg(target_os = "linux")]
    linux_primary: LinuxPrimaryClipboard,
    renderer: WallRenderer,
    depth: wgpu::TextureView,
    surface: wgpu::Surface<'static>,
    config: wgpu::SurfaceConfiguration,
    window: Arc<Window>,
    /// Renderer scale that makes a cell [`WORLD_CELL_HEIGHT`] tall.
    cell_scale: f32,
}

#[cfg(feature = "egui-ui")]
impl Gfx {
    fn ensure_ui(&mut self, device: &wgpu::Device) -> &mut WallUi {
        self.ui.get_or_insert_with(|| {
            let _s = wall_render::startup::span("egui_init");
            WallUi::new(device, &self.window, self.config.format)
        })
    }
}

/// Returns `true` if `id` is a local `agents` extra-namespace panel id (`gx-<name>` or
/// `agents/agent-<name>` for unclean or >61-char names).
pub(super) fn is_local_agent_panel_id(id: &str) -> bool {
    id.strip_prefix("gx-").is_some_and(|s| !s.is_empty())
        || id
            .strip_prefix("agents/agent-")
            .is_some_and(|s| !s.is_empty())
}

/// Canonical canvas terminal id for local agent `name` in the `"agents"` extra namespace,
/// matching [`term_session::wall_id_for_extra`] verbatim (even for unclean or >61-char names).
pub(super) fn local_agent_panel_id(name: &str) -> String {
    term_session::wall_id_for_extra("agents", &format!("agent-{name}"))
}

/// Builds a dismissible `[exited]` card [`wall_core::wall::TerminalAppeared`] for a saved local
/// agent panel whose PTY is not currently running in `agents` termd at boot or import, preserving
/// its durable position and group until explicit cleanup, resume, or user Dismiss.
pub(super) fn restored_local_exited_appeared(
    id: &str,
    sessions: &term_session::Sessions,
    now_ms: u64,
) -> wall_core::wall::TerminalAppeared {
    let mut appeared = wall_core::wall::TerminalAppeared::adopted(id.to_owned(), 80, 24)
        .with_role(wall_core::conn::Role::Attach)
        .with_conn_state(wall_core::conn::PanelConnState::Ended {
            exit: None,
            ended_at_ms: Some(now_ms),
            ended_at_approx: true,
            dismissible: true,
        });
    if let Some(title) = sessions.default_title_for(id) {
        appeared = appeared.with_title(title);
    }
    appeared
}

/// Extends `base_live_ids` with every saved remote `<host>/<ns>/<terminal>`, legacy shorthand
/// `<name>@<host>`, and saved local agent (`gx-*` / `agents/agent-*`) panel id in `wall.store()`
/// so `Wall::set_live_terminals` never prunes saved agent or remote layout, groups, or `[exited]`
/// cards by absence.
pub(super) fn preserved_live_ids(
    wall: &wall_core::wall::Wall,
    base_live_ids: &[String],
) -> Vec<String> {
    let mut out = base_live_ids.to_vec();
    for id in wall.store().known_terminal_ids() {
        if (wall_core::conn::is_remote_terminal_id(&id)
            || wall_core::conn::is_legacy_remote_shorthand_id(&id)
            || is_local_agent_panel_id(&id))
            && !out.iter().any(|existing| existing == &id)
        {
            out.push(id);
        }
    }
    out
}

/// Optional unlinked-host SSH fallback remembered while an async remote attach is waiting for
/// bus `stream.sock` dial/subscribe completion.
#[derive(Clone, Debug)]
pub(super) struct PendingRemoteFallback {
    pub unlinked_fallback_argv: Option<Vec<String>>,
    pub cols: u32,
    pub rows: u32,
}

/// Maps a boot-restored remote attach failure into the non-live card state kept at the panel's
/// saved canvas position so `store.prune` never deletes saved layout metadata.
///
/// - `BusStreamUnavailable` (A2): fail loud (`Lost(BusStreamUnavailable)`), never silent endless
///   `Reconnecting`.
/// - `HostOffline`: transient link state (`Reconnecting(HostOffline)`); `BusLinkWatcher`
///   auto-dials when `HostLink(up: true)` arrives.
/// - `Timeout`: `Lost(Timeout)` with manual Retry only (zero auto-redial).
/// - `NoTerminal { ended }`: exact `Ended` timestamp/exit when `g3d-termd` 1.10 returned
///   `EndedInfo`, else approximate `Ended`.
pub(super) fn restored_remote_failure_state(
    remote_id: &str,
    err: &term_session::RemoteAttachError,
    now_ms: u64,
) -> wall_core::conn::PanelConnState {
    let host = wall_core::conn::remote_terminal_host(remote_id).map(str::to_owned);
    match err {
        term_session::RemoteAttachError::NoTerminal { ended, .. } => match ended {
            Some(info) => wall_core::conn::PanelConnState::Ended {
                exit: info.exit.as_ref().map(|e| wall_core::conn::PanelExitInfo {
                    code: e.code,
                    signal: e.signal.clone(),
                }),
                ended_at_ms: Some(info.at_ms),
                ended_at_approx: false,
                dismissible: true,
            },
            None => wall_core::conn::PanelConnState::Ended {
                exit: None,
                ended_at_ms: Some(now_ms),
                ended_at_approx: true,
                dismissible: true,
            },
        },
        term_session::RemoteAttachError::NoHost(_) => wall_core::conn::PanelConnState::Lost {
            reason: wall_core::conn::LostReason::HostUnreachable,
            host,
            detail: err.to_string(),
        },
        term_session::RemoteAttachError::HostOffline(_) => {
            wall_core::conn::PanelConnState::Reconnecting {
                reason: wall_core::conn::ReconnectReason::HostOffline,
                host,
            }
        }
        term_session::RemoteAttachError::BusDown(_) => {
            wall_core::conn::PanelConnState::Reconnecting {
                reason: wall_core::conn::ReconnectReason::BusDropped,
                host,
            }
        }
        term_session::RemoteAttachError::BusStreamUnavailable(_) => {
            wall_core::conn::PanelConnState::Lost {
                reason: wall_core::conn::LostReason::BusStreamUnavailable,
                host,
                detail: err.to_string(),
            }
        }
        term_session::RemoteAttachError::Timeout(_) => wall_core::conn::PanelConnState::Lost {
            reason: wall_core::conn::LostReason::Timeout,
            host,
            detail: err.to_string(),
        },
        term_session::RemoteAttachError::Refused(_)
        | term_session::RemoteAttachError::TooMany(_) => wall_core::conn::PanelConnState::Lost {
            reason: wall_core::conn::LostReason::Refused,
            host,
            detail: err.to_string(),
        },
        term_session::RemoteAttachError::BadRequest(_)
        | term_session::RemoteAttachError::TransientTransport(_)
        | term_session::RemoteAttachError::Other(_) => wall_core::conn::PanelConnState::Lost {
            reason: wall_core::conn::LostReason::Failed,
            host,
            detail: err.to_string(),
        },
    }
}

/// Converts an app-agnostic [`term_session::PanelConnState`] into [`wall_core::conn::PanelConnState`].
pub(super) fn conn_state_to_wall(
    state: &term_session::PanelConnState,
) -> wall_core::conn::PanelConnState {
    match state {
        term_session::PanelConnState::Live {
            instance,
            generation,
        } => wall_core::conn::PanelConnState::Live {
            instance: instance.clone(),
            generation: *generation,
        },
        term_session::PanelConnState::Reconnecting { reason, host } => {
            wall_core::conn::PanelConnState::Reconnecting {
                reason: match reason {
                    term_session::ReconnectReason::TermdRestart => {
                        wall_core::conn::ReconnectReason::TermdRestart
                    }
                    term_session::ReconnectReason::HostOffline => {
                        wall_core::conn::ReconnectReason::HostOffline
                    }
                    term_session::ReconnectReason::BusDropped => {
                        wall_core::conn::ReconnectReason::BusDropped
                    }
                    term_session::ReconnectReason::Waking => {
                        wall_core::conn::ReconnectReason::Waking
                    }
                    term_session::ReconnectReason::NetworkChanged => {
                        wall_core::conn::ReconnectReason::NetworkChanged
                    }
                },
                host: host.clone(),
            }
        }
        term_session::PanelConnState::Lost {
            reason,
            host,
            detail,
        } => wall_core::conn::PanelConnState::Lost {
            reason: match reason {
                term_session::LostReason::BrainFailed => wall_core::conn::LostReason::BrainFailed,
                term_session::LostReason::HolderLost => wall_core::conn::LostReason::HolderLost,
                term_session::LostReason::NamespaceReset => {
                    wall_core::conn::LostReason::NamespaceReset
                }
                term_session::LostReason::HostUnreachable => {
                    wall_core::conn::LostReason::HostUnreachable
                }
                term_session::LostReason::BridgeFailed => wall_core::conn::LostReason::BridgeFailed,
                term_session::LostReason::BusStreamUnavailable => {
                    wall_core::conn::LostReason::BusStreamUnavailable
                }
                term_session::LostReason::Timeout => wall_core::conn::LostReason::Timeout,
                term_session::LostReason::Refused => wall_core::conn::LostReason::Refused,
                term_session::LostReason::Failed => wall_core::conn::LostReason::Failed,
            },
            host: host.clone(),
            detail: detail.clone(),
        },
        term_session::PanelConnState::Ended {
            exit,
            ended_at_ms,
            ended_at_approx,
            dismissible,
        } => wall_core::conn::PanelConnState::Ended {
            exit: exit.as_ref().map(|e| wall_core::conn::PanelExitInfo {
                code: e.code,
                signal: e.signal.clone(),
            }),
            ended_at_ms: *ended_at_ms,
            ended_at_approx: *ended_at_approx,
            dismissible: *dismissible,
        },
    }
}

/// Converts a wall-core [`wall_core::keymap::TerminalKey`] into a [`term_session::TermKey`].
pub(super) fn wall_key_to_term(k: &wall_core::keymap::TerminalKey) -> term_session::TermKey {
    term_session::TermKey {
        code: k.code.clone(),
        key: k.key.clone(),
        mods: k.mods.iter().map(|m| (*m).to_string()).collect(),
        text: k.text.clone(),
        action: match k.action {
            wall_core::keymap::TerminalKeyAction::Press => term_session::KeyAction::Press,
            wall_core::keymap::TerminalKeyAction::Repeat => term_session::KeyAction::Repeat,
            wall_core::keymap::TerminalKeyAction::Release => term_session::KeyAction::Release,
        },
        option_as_alt: match k.option_as_alt {
            wall_core::keymap::OptionAsAlt::Auto => term_session::OptionAsAlt::Auto,
            wall_core::keymap::OptionAsAlt::True => term_session::OptionAsAlt::True,
            wall_core::keymap::OptionAsAlt::False => term_session::OptionAsAlt::False,
        },
    }
}

/// Converts a wall-core [`wall_core::pointer::TerminalMouseEvent`] into a
/// [`term_session::TermMouseEvent`].
pub(super) fn wall_mouse_to_term(
    ev: &wall_core::pointer::TerminalMouseEvent,
) -> term_session::TermMouseEvent {
    term_session::TermMouseEvent {
        action: match ev.action {
            wall_core::mouse::MouseAction::Press => term_session::MouseAction::Press,
            wall_core::mouse::MouseAction::Release => term_session::MouseAction::Release,
            wall_core::mouse::MouseAction::Move => term_session::MouseAction::Move,
        },
        button: match ev.button {
            wall_core::pointer::ProgramMouseButton::Left => term_session::MouseButton::Left,
            wall_core::pointer::ProgramMouseButton::Middle => term_session::MouseButton::Middle,
            wall_core::pointer::ProgramMouseButton::Right => term_session::MouseButton::Right,
            wall_core::pointer::ProgramMouseButton::Back => term_session::MouseButton::Extra(8),
            wall_core::pointer::ProgramMouseButton::Forward => term_session::MouseButton::Extra(9),
            wall_core::pointer::ProgramMouseButton::None => term_session::MouseButton::None,
        },
        col: ev.col,
        row: ev.row,
        mods: ev.mod_names().iter().map(|m| (*m).to_string()).collect(),
    }
}

struct App {
    /// Before `ctx`: dropped first, and cleared in `exiting` while the event
    /// loop's display connection is still open.
    gfx: Option<Gfx>,
    ctx: GpuContext,
    opts: Option<WallOptions>,
    persistent_ns: Option<String>,
    /// How this process was started (`wall.mode`), for a namespace-backed window;
    /// `None` for a test pattern or a counted run, which offer no switch.
    run_mode_info: Option<wall_core::run_mode::RunModeInfo>,
    proxy: EventLoopProxy<Wake>,
    wall: Option<Wall>,
    terms: Option<Terminals>,
    /// Resolved `agent` program from `WallAgentsOptions`: attach terminals run it, and its data
    /// directory gives the default `<rmuxai data dir>/bus/stream.sock` until the bus says.
    agent_program: Option<PathBuf>,
    /// The `stream.sock` last handed to the terminal sessions (from the bus's `hello`).
    applied_stream_socket: Option<PathBuf>,
    /// Deduplicates A2 `BusStreamUnavailable` user notices across batches until the bus stream
    /// recovers or the user explicitly retries a panel.
    bus_stream_unavailable_notified: bool,
    /// Legacy `attached` entries (`panel_id -> target`) whose canonical remote id failed
    /// validation so A3 catch-up logs once and skips per-pump snapshot clones until target changes (M3a).
    skipped_legacy_ssh_targets: BTreeMap<String, String>,
    /// Unlinked-host fallback args awaiting completion of non-blocking `AttachTerminal` requests
    /// while `stream.sock` dials or subscribes off-thread.
    pending_remote_attaches: HashMap<String, PendingRemoteFallback>,
    /// Tracks fleet host reachability transitions so a host returning `Alive` (or the fleet
    /// leaving stale) nudges `Sessions::probe_with_reason(Some("alive"))`.
    fleet_sync: pump::FleetHostSync,
    agents: Option<wall_agents::WallAgents>,
    /// The Agent View panel's retained state (cards, drags, side outputs), drawn and applied
    /// through [`crate::agents_panel::WallAgentsPanel`].
    #[cfg(feature = "egui-ui")]
    agent_panel_state: wall_ui::panels::agent_view::AgentViewPanelState,
    /// The termd namespace `wall.focus.publish` names for local terminals: `Some` for a
    /// namespace-backed, non-scripted wall (the only kind that publishes focus).
    focus_ns: Option<String>,
    /// OS wake (`PrepareForSleep` / IOKit) and network-change (`AF_NETLINK` / `NWPathMonitor`)
    /// listeners that nudge immediate link and fleet probes (zero timers).
    os_events: Option<crate::os_events::OsEventListeners>,
    /// Queued OS wake/network events waiting for the next event-loop pump.
    os_event_queue:
        Arc<std::sync::Mutex<std::collections::VecDeque<crate::os_events::OsEventReason>>>,
    /// Active layered configuration snapshot (`t120`), diffed on live reload.
    runtime_config: wall_core::live_config::WallRuntimeConfig,
    /// One-run CLI overrides that live config reloads never clobber.
    cli_overrides: wall_core::live_config::WallCliOverrides,
    /// Re-reads the layered configuration files when [`Self::config_watcher`] fires.
    config_reloader: Option<ConfigReloader>,
    /// Coalesced dirty flag set by [`Self::config_watcher`] and drained in `pump()`.
    config_reload_pending: Arc<std::sync::atomic::AtomicBool>,
    /// Event-driven (`inotify`/`kqueue`) watcher over user/launch config files.
    config_watcher: Option<crate::config_watch::ConfigWatcher>,
    /// Keypress-to-glyph timing (`app.latency`).
    latency: crate::latency::KeyLatency,
    /// The socket `wallctl` reaches this wall by; None if it could not bind
    /// (another wall holds the namespace) or the wall has no namespace.
    control: Option<wall_control::Server>,
    /// A frame `wallctl app.shot PATH` asked to keep, answered once it is written.
    pending_shot: Option<(PathBuf, wall_control::Responder)>,
    quit: bool,
    modifiers: ModifiersState,
    /// The pointer in logical pixels from the window's top-left.
    cursor: Point,
    /// Buttons held, as the web's `buttons` bitmask.
    buttons: u8,
    /// The last left release: when and where (for double clicks).
    last_release: Option<(f64, Point)>,
    /// The renderer keys a terminal's GPU buffers by a monotonic number.
    render_ids: RenderIds,
    start: Instant,
    last_tick: Instant,
    /// The wall said something is still moving: draw again without waiting.
    animating: bool,
    frames: u64,
    exit_after: Option<u64>,
    #[cfg(feature = "egui-ui")]
    hud_open: bool,
    #[cfg(feature = "egui-ui")]
    panels: wall_ui::mount::Panels,
    #[cfg(feature = "egui-ui")]
    ui_repaint_at: Option<Instant>,
    blink_repaint_at: Option<Instant>,
    /// A key went to a terminal and nothing else changed: its echo draws the
    /// frame (`pump`), and this redraws if none came by then (`KEY_ECHO_FALLBACK`).
    key_echo_at: Option<Instant>,
    /// Bumped by whatever can change what the egui panels show other than the
    /// wall's own frame and model: input, control commands, the agent feed.
    ui_epoch: u64,
    /// What the kept egui frame was laid out from: the model's generation,
    /// preview generation (when palette is open), `ui_epoch`, whether canvas
    /// motion suppressed bar buttons, and the wall's frame then (`WallUi::reuse`).
    #[cfg(feature = "egui-ui")]
    ui_kept_for: Option<(u64, u64, u64, bool, Box<Described>)>,
    /// When egui asked to run again (an animation, a hold's ring, a timer):
    /// from then on the kept frame is stale. Cleared only by a run.
    #[cfg(feature = "egui-ui")]
    ui_rerun_at: Option<Instant>,
    /// Active until shortly after the last trackpad wheel/pinch pan/zoom so
    /// title-bar hover buttons stay hidden mid-gesture (matching mouse drags)
    /// and never bust the offscreen UI cache during smooth panning.
    camera_gesture_until: Option<Instant>,
    /// True when the previous `CursorMoved` event landed over an `egui` panel,
    /// so leaving a panel schedules one redraw to clear hover highlights while
    /// moving across empty canvas does not redraw on every pixel.
    #[cfg(feature = "egui-ui")]
    was_over_ui: bool,
    /// Last drawn scrolled-back jump-to-live pills (back-to-front by Z), for hover/click.
    scrollback_pills: Vec<wall_render::describe::ScrollbackPillHit>,
    /// Terminal whose scrolled-back pill is currently under the pointer.
    hovered_scrollback_pill: Option<String>,
    /// Terminal whose scrolled-back pill received a primary press (released click runs jump-live).
    pressed_scrollback_pill: Option<String>,
    /// Last drawn non-`Live` connection-state action targets (`Retry` / `Dismiss` buttons and
    /// clickable title-bar badges, back-to-front by Z).
    conn_actions: Vec<wall_render::describe::ConnActionHit>,
    /// Connection-state action currently under the pointer.
    hovered_conn_action: Option<(String, wall_render::describe::ConnActionKind)>,
    /// Connection-state action that received a primary press (released click runs retry/dismiss).
    pressed_conn_action: Option<(String, wall_render::describe::ConnActionKind)>,
    /// Last seen scrollback state per live terminal so async `ViewReply` / `status_follow`
    /// metadata updates trigger a redraw even when `screen.generation` did not change.
    scrollback_snapshot: HashMap<String, wall_render::describe::TerminalScrollback>,
    win: crate::window::WindowLifecycle,
    /// Next wake deadline while `termd` is in a restarting/unreachable trouble state
    /// so the rules' notice grace timers advance even while the window is idle.
    termd_tick_at: Option<Instant>,
    /// Background `g3d-termd` connect/spawn/list/adopt in flight at startup.
    pending_termd: Option<wall_render::startup::PendingTermd>,
    /// True while waiting for initial `g3d-termd` startup (shows `"starting termd..."` notice).
    starting_termd: bool,
    occluded: bool,
    /// OS window occlusion reported exclusively by `WindowEvent::Occluded` (supported on macOS,
    /// iOS, and Web in winit 0.30; unsupported on Wayland/X11/Windows). Kept separate from
    /// [`Self::occluded`] (which also reacts to swapchain `Cst::Timeout`/`Cst::Occluded` for
    /// animation throttling) so a transient surface timeout never tears down the Fleet feed and
    /// an idle Wayland/X11 wall can never get stuck hidden waiting for a redraw.
    window_occluded: bool,
    /// How many times the OS reported the window covered since it opened (`app.where`'s
    /// `window` line), so a smoke run that was covered is told apart from a real failure.
    times_covered: u32,
    /// `GLYPH_WALL_VISIBILITY=always` (smoke scripts): the agents feed runs as if the window
    /// were visible, even when it is covered or minimised. Off by default.
    agents_ignore_visibility: bool,
    wakes: Arc<WakeGate>,
    perf: crate::perf::WallPerf,
    /// Active OS dead-key or IME preedit composition string (`WindowEvent::Ime(Ime::Preedit)`).
    ime_preedit: Option<String>,
    /// Active `wallctl app.ime preedit` composition string; kept separate from [`Self::ime_preedit`]
    /// because Wayland `zwp_text_input_v3.done` replies to earlier `set_ime_cursor_area` commits
    /// make winit emit `Ime::Preedit("", None)` asynchronously.
    script_ime_preedit: Option<String>,
    /// Last quantized logical `(x, y, w, h)` sent to `Window::set_ime_cursor_area`.
    last_ime_area: Option<(i32, i32, u32, u32)>,
    #[cfg(target_os = "macos")]
    macos_option_as_alt: Option<winit::platform::macos::OptionAsAlt>,
    /// Monotonic synthetic clock advance (`ms`) applied by timed scripted sequences (`app.wheel_seq`).
    clock_offset_ms: f64,
    /// Last text written by `WallEffect::WriteClipboard` (inspected via `app.clipboard`).
    last_copied: Option<String>,
    /// Process-local clipboard used when `GLYPH_WALL_CLIPBOARD=memory` is set so automated
    /// smoke tests never read or overwrite a user's live OS clipboard.
    memory_clipboard: Option<String>,
    /// Process-local stand-in for Linux's `PRIMARY` selection when `GLYPH_WALL_CLIPBOARD=memory`.
    memory_primary: Option<String>,
    /// Last `wall.model().selection_clipboard()` value synced out to `PRIMARY`.
    last_synced_selection_clip: String,
    /// Where the middle mouse button went down, and whether it travelled past `DRAG_SLOP_PX`.
    middle_press_pos: Option<Point>,
    middle_dragged: bool,
    /// External files currently hovering over the window (`WindowEvent::HoveredFile`).
    hovered_files: Vec<PathBuf>,
    /// External files dropped in the current event batch (`WindowEvent::DroppedFile`),
    /// coalesced into one shell-quoted paste before `about_to_wait` sleeps.
    pending_dropped_files: Vec<PathBuf>,
    use_memory_clipboard: bool,
}

#[derive(Default)]
struct WakeGate {
    pending: std::sync::atomic::AtomicBool,
    redraw_armed: std::sync::atomic::AtomicBool,
}

fn epoch_now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_millis() as u64)
}

/// A screen as text, a line a row, trailing blanks and blank rows dropped.
fn screen_text(s: &Screen) -> String {
    let mut out = String::new();
    for r in 0..s.rows {
        let line: String = s
            .row(r)
            .iter()
            .map(|c| {
                if c.content == 0 {
                    " ".into()
                } else {
                    s.content_str(c).into_owned()
                }
            })
            .collect();
        let line = line.trim_end();
        if !line.is_empty() {
            out.push_str(line);
            out.push('\n');
        }
    }
    out
}

impl App {
    fn scale_factor(&self) -> f64 {
        self.win.scale_factor()
    }

    fn now_ms(&self) -> f64 {
        self.start.elapsed().as_secs_f64() * 1000.0 + self.clock_offset_ms
    }

    fn mods(&self) -> Mods {
        crate::keys::mods(self.modifiers)
    }

    fn redraw(&self) {
        if let Some(g) = &self.gfx {
            if !self.occluded {
                self.wakes
                    .redraw_armed
                    .store(true, std::sync::atomic::Ordering::SeqCst);
            }
            g.window.request_redraw();
        }
    }
}

impl ApplicationHandler<Wake> for App {
    fn resumed(&mut self, event_loop: &ActiveEventLoop) {
        if self.gfx.is_none() {
            self.open(event_loop);
        }
    }

    fn user_event(&mut self, event_loop: &ActiveEventLoop, _wake: Wake) {
        self.wakes
            .pending
            .store(false, std::sync::atomic::Ordering::SeqCst);
        self.perf.record_wake();
        if self.perf.should_exit_on_wake(self.quit) {
            event_loop.exit();
            return;
        }
        self.poll_pending_termd();
        if self
            .gfx
            .as_mut()
            .is_some_and(|g| g.renderer.poll_ready_pipelines())
        {
            self.redraw();
        }
        if self
            .gfx
            .as_mut()
            .is_some_and(|g| g.renderer.poll_shaders(&self.ctx.device))
        {
            self.redraw();
        }
        let served = Instant::now();
        self.serve_control();
        let ms = served.elapsed().as_secs_f64() * 1000.0;
        if ms > SLOW_EVENT_MS {
            log::warn!("wall input: control requests held the thread {ms:.0} ms");
        }
        self.pump(true);
    }

    fn window_event(&mut self, event_loop: &ActiveEventLoop, id: WindowId, event: WindowEvent) {
        // A person's click or drag that seems not to land: say which event held the thread.
        let kind = match &event {
            WindowEvent::MouseInput { .. } => "mouse button",
            WindowEvent::CursorMoved { .. } => "pointer move",
            WindowEvent::KeyboardInput { .. } => "key",
            WindowEvent::MouseWheel { .. } => "wheel",
            WindowEvent::RedrawRequested => "redraw",
            _ => "window",
        };
        let started = Instant::now();
        self.window_event_timed(event_loop, id, event);
        let ms = started.elapsed().as_secs_f64() * 1000.0;
        if ms > SLOW_EVENT_MS {
            log::warn!("wall input: a {kind} event took {ms:.0} ms to handle");
        }
    }

    fn exiting(&mut self, _event_loop: &ActiveEventLoop) {
        if let Some(g) = &self.gfx {
            self.win.record_window_state(&g.window);
        }
        self.win.flush_save_now();
        fn timed(what: &str, step: impl FnOnce()) {
            let started = Instant::now();
            step();
            let took = started.elapsed();
            if took > std::time::Duration::from_millis(500) {
                log::warn!("wall exit: {what} took {:.1} s", took.as_secs_f64());
            }
        }
        // The published focus needs no clear: the bus clears it when this wall's
        // control.sock connection closes, and never over a successor's newer focus.
        // The control socket goes first: a wall taking the
        // namespace over waits for it, and gave up once (2026-12-03, 30 s)
        // while the steps below were still running. Each later step that is
        // slow says so.
        self.control = None;
        // The egui layer, the surface and the window go while the event
        // loop's display connection is still alive (see `Gfx`).
        timed("clearing the GPU probes", || self.perf.clear_gpu());
        timed("stopping OS event listeners", || self.os_events = None);
        timed("stopping config watcher", || self.config_watcher = None);
        timed("stopping the agent feeds", || self.agents = None);
        timed("dropping the window and renderer", || self.gfx = None);
    }

    fn about_to_wait(&mut self, event_loop: &ActiveEventLoop) {
        const COVERED_TICK: std::time::Duration = std::time::Duration::from_millis(32);
        self.poll_pending_termd();
        if self
            .gfx
            .as_mut()
            .is_some_and(|g| g.renderer.poll_ready_pipelines())
        {
            self.redraw();
        }
        if self
            .gfx
            .as_mut()
            .is_some_and(|g| g.renderer.poll_shaders(&self.ctx.device))
        {
            self.redraw();
        }
        let served = Instant::now();
        self.serve_control();
        let ms = served.elapsed().as_secs_f64() * 1000.0;
        if ms > SLOW_EVENT_MS {
            log::warn!("wall input: control requests held the thread {ms:.0} ms");
        }
        self.flush_dropped_files();
        self.win.flush_save_if_due();
        if self.quit || self.perf.should_exit_on_wake(false) {
            event_loop.exit();
            return;
        }
        // Something is still moving (an eased camera, a glide), a counted run
        // is advancing, or an offscreen shot is pending: ask for a redraw, and
        // when covered tick at a low rate (~31 Hz) instead of spinning.
        if self.pending_shot.is_some() {
            self.draw(false);
        }
        if self.exit_after.is_some_and(|n| self.frames >= n) {
            event_loop.exit();
            return;
        }
        if self.win.is_minimized_or_zero() && self.exit_after.is_none() && !self.perf.is_enabled() {
            self.blink_repaint_at = None;
            event_loop.set_control_flow(ControlFlow::Wait);
            return;
        }
        let counted = self.exit_after.is_some();
        if counted || self.animating {
            if self.occluded && !self.perf.is_enabled() {
                if self.last_tick.elapsed() >= COVERED_TICK {
                    self.draw(false);
                    if self.exit_after.is_some_and(|n| self.frames >= n) {
                        event_loop.exit();
                        return;
                    }
                    self.redraw();
                }
                if self.exit_after.is_some() || self.animating {
                    let wait = COVERED_TICK.saturating_sub(self.last_tick.elapsed());
                    event_loop.set_control_flow(ControlFlow::WaitUntil(Instant::now() + wait));
                    return;
                }
            } else {
                self.redraw();
                if self.animating || counted {
                    let (perf_exit, cf) = self.perf.control_flow(self.frames, self.animating, None);
                    if perf_exit {
                        event_loop.exit();
                    } else {
                        event_loop.set_control_flow(cf);
                    }
                    return;
                }
            }
        }
        let now = Instant::now();
        let mut next_repaint: Option<Instant> = None;
        if let Some(deadline) = self.camera_gesture_until {
            if now >= deadline {
                self.camera_gesture_until = None;
                self.redraw();
            } else {
                next_repaint = Some(next_repaint.map_or(deadline, |d| d.min(deadline)));
            }
        }
        #[cfg(feature = "egui-ui")]
        if let Some(deadline) = self.ui_repaint_at {
            let redraw_armed = self
                .wakes
                .redraw_armed
                .load(std::sync::atomic::Ordering::SeqCst);
            match plan_ui_repaint(
                now,
                deadline,
                self.last_tick,
                self.occluded,
                self.perf.is_enabled(),
                redraw_armed,
                COVERED_TICK,
            ) {
                UiRepaintAction::WaitUntil(at) => {
                    next_repaint = Some(next_repaint.map_or(at, |d| d.min(at)));
                }
                UiRepaintAction::RequestRedraw {
                    request,
                    fallback_wake,
                } => {
                    if request {
                        self.redraw();
                    }
                    next_repaint =
                        Some(next_repaint.map_or(fallback_wake, |d| d.min(fallback_wake)));
                }
                UiRepaintAction::DrawOffscreen => {
                    self.draw(false);
                    if let Some(next_deadline) = self.ui_repaint_at {
                        let wake = if self.occluded && !self.perf.is_enabled() {
                            next_deadline.max(self.last_tick + COVERED_TICK)
                        } else {
                            next_deadline
                        };
                        next_repaint = Some(next_repaint.map_or(wake, |d| d.min(wake)));
                    }
                    if self.animating && self.occluded && !self.perf.is_enabled() {
                        let wake = self.last_tick + COVERED_TICK;
                        next_repaint = Some(next_repaint.map_or(wake, |d| d.min(wake)));
                    }
                }
            }
        }
        if let Some(deadline) = self.key_echo_at {
            if now >= deadline {
                self.key_echo_at = None;
                self.redraw();
            } else {
                next_repaint = Some(next_repaint.map_or(deadline, |d| d.min(deadline)));
            }
        }
        if let Some(deadline) = self.blink_repaint_at {
            if now >= deadline {
                self.blink_repaint_at = None;
                self.redraw();
            } else {
                next_repaint = Some(next_repaint.map_or(deadline, |d| d.min(deadline)));
            }
        }
        if let Some(deadline) = self.termd_tick_at {
            if now >= deadline {
                self.termd_tick_at = None;
                self.redraw();
                if self.last_tick.elapsed() >= std::time::Duration::from_millis(180) {
                    self.draw(false);
                }
            } else {
                next_repaint = Some(next_repaint.map_or(deadline, |d| d.min(deadline)));
            }
        }
        let (perf_exit, cf) = self
            .perf
            .control_flow(self.frames, self.animating, next_repaint);
        if perf_exit {
            event_loop.exit();
        } else {
            event_loop.set_control_flow(cf);
        }
    }
}

/// An event that takes longer than this to handle is logged (a person feels it as a click or a
/// drag that doesn't land).
const SLOW_EVENT_MS: f64 = 50.0;

impl App {
    fn window_event_timed(
        &mut self,
        event_loop: &ActiveEventLoop,
        _id: WindowId,
        event: WindowEvent,
    ) {
        if let WindowEvent::CursorMoved { position, .. } = &event {
            let sf = self.scale_factor();
            self.cursor = Point::new(position.x / sf, position.y / sf);
        }
        #[cfg(feature = "egui-ui")]
        let wall_chord_bypass = match &event {
            WindowEvent::KeyboardInput {
                event: kev,
                is_synthetic: false,
                ..
            } => {
                let menu_open = self.wall.as_ref().is_some_and(|w| w.menu().is_some());
                let opt_alt = self
                    .wall
                    .as_ref()
                    .map_or(OptionAsAlt::Auto, |w| w.config().option_as_alt);
                let mapped = crate::keys::key_event(kev, self.modifiers, opt_alt);
                !menu_open && chord_bypasses_panel_input(&mapped)
            }
            _ => false,
        };
        #[cfg(feature = "egui-ui")]
        let panels_want_keys = self
            .wall
            .as_ref()
            .is_some_and(|w| self.panels.wants_keyboard(w))
            || self
                .agents
                .as_ref()
                .is_some_and(|_| self.agent_panel_state.wants_keyboard);
        #[cfg(feature = "egui-ui")]
        let egui_wants_keys = self
            .gfx
            .as_ref()
            .and_then(|g| g.ui.as_ref())
            .is_some_and(|ui| ui.context().egui_wants_keyboard_input());
        // Pointer motion, the wheel, a pinch, and keystrokes going strictly to
        // a terminal (not any panel) cannot change what an egui panel displays;
        // if a chord mutates wall state, `generation` / `ui_frame_matches` catches it.
        #[cfg(feature = "egui-ui")]
        let terminal_only_key = matches!(
            event,
            WindowEvent::KeyboardInput { .. }
                | WindowEvent::ModifiersChanged(_)
                | WindowEvent::Ime(_)
        ) && !panels_want_keys
            && !egui_wants_keys;
        #[cfg(not(feature = "egui-ui"))]
        let terminal_only_key = false;
        if !terminal_only_key
            && !matches!(
                event,
                WindowEvent::CursorMoved { .. }
                    | WindowEvent::MouseWheel { .. }
                    | WindowEvent::PinchGesture { .. }
                    | WindowEvent::RedrawRequested
                    | WindowEvent::Moved(_)
            )
        {
            self.ui_epoch += 1;
        }
        #[cfg(feature = "egui-ui")]
        let pointer_over_ui = self
            .gfx
            .as_ref()
            .and_then(|g| g.ui.as_ref())
            .is_some_and(|ui| {
                pointer_target(ui.is_active(), ui.context(), self.cursor, self.buttons)
                    == PointerTarget::Ui
            });
        // A press with no panel under it that still goes to egui: egui's pointer state is stale
        // (a drag it thinks still runs, a hover it last saw). Said, so a lost click can be found.
        #[cfg(feature = "egui-ui")]
        if pointer_over_ui
            && matches!(
                event,
                WindowEvent::MouseInput {
                    state: ElementState::Pressed,
                    ..
                }
            )
        {
            if let Some(ctx) = self
                .gfx
                .as_ref()
                .and_then(|g| g.ui.as_ref())
                .map(|ui| ui.context())
            {
                let p = egui::pos2(self.cursor.x as f32, self.cursor.y as f32);
                let layer = ctx.layer_id_at(p);
                if layer.is_none_or(|l| l.order == egui::Order::Background) {
                    log::warn!(
                        "wall input: a press at {:.0},{:.0} with no panel under it went to the UI \
                         (egui using the pointer: {}, wants it: {}, over egui: {}, its pointer at {:?})",
                        p.x,
                        p.y,
                        ctx.egui_is_using_pointer(),
                        ctx.egui_wants_pointer_input(),
                        ctx.is_pointer_over_egui(),
                        ctx.pointer_latest_pos(),
                    );
                }
            }
        }
        #[cfg(feature = "egui-ui")]
        let egui_dragging = self
            .gfx
            .as_ref()
            .and_then(|g| g.ui.as_ref())
            .is_some_and(|ui| ui.context().dragged_id().is_some());
        #[cfg(feature = "egui-ui")]
        // The wheel and a pinch over the canvas move the canvas: egui is not
        // told, or it smooths a scroll nothing of its own takes and asks to
        // repaint every frame while it does. Canvas drags likewise stay out of
        // egui so a canvas press/drag never holds egui's pointer state open.
        let canvas_gesture = matches!(
            event,
            WindowEvent::MouseWheel { .. } | WindowEvent::PinchGesture { .. }
        ) && !pointer_over_ui;
        #[cfg(feature = "egui-ui")]
        let canvas_drag_move =
            self.buttons != 0 && matches!(event, WindowEvent::CursorMoved { .. });
        #[cfg(feature = "egui-ui")]
        let canvas_mouse_event = match event {
            WindowEvent::MouseInput {
                state: ElementState::Pressed,
                ..
            } => !pointer_over_ui,
            WindowEvent::MouseInput {
                state: ElementState::Released,
                ..
            } => self.buttons != 0 && !egui_dragging,
            _ => false,
        };
        #[cfg(feature = "egui-ui")]
        let feed_ui = !wall_chord_bypass
            && !canvas_gesture
            && !canvas_drag_move
            && !canvas_mouse_event
            && !matches!(event, WindowEvent::RedrawRequested)
            && (!matches!(
                event,
                WindowEvent::KeyboardInput { .. } | WindowEvent::Ime(_)
            ) || panels_want_keys
                || egui_wants_keys);
        #[cfg(feature = "egui-ui")]
        let ui_outcome = match (&mut self.gfx, feed_ui) {
            (Some(g), true) => g.ui.as_mut().map_or_else(UiEventOutcome::default, |ui| {
                ui.on_window_event(&g.window, &event)
            }),
            _ => UiEventOutcome::default(),
        };
        #[cfg(feature = "egui-ui")]
        let (ui_pointer, ui_keys) = (
            self.pointer_goes_to_ui(&ui_outcome),
            !wall_chord_bypass
                && (ui_outcome.consumed || ui_outcome.wants_keyboard || panels_want_keys),
        );
        #[cfg(feature = "egui-ui")]
        {
            let is_cursor_move = matches!(event, WindowEvent::CursorMoved { .. });
            // `egui_winit` unconditionally returns `repaint: true` on `CursorMoved`;
            // only redraw for UI when the pointer is over a panel or just left one.
            if ui_outcome.repaint && (!is_cursor_move || ui_pointer || self.was_over_ui) {
                self.redraw();
            }
            if is_cursor_move {
                self.was_over_ui = ui_pointer;
            }
        }
        #[cfg(not(feature = "egui-ui"))]
        let (ui_pointer, ui_keys) = (false, false);

        match event {
            WindowEvent::CloseRequested => event_loop.exit(),
            WindowEvent::Moved(_) => {
                if let Some(g) = &self.gfx {
                    self.win.on_moved(&g.window);
                }
            }
            WindowEvent::Focused(focused) => self.focused(focused),
            WindowEvent::Occluded(occluded) => {
                if occluded && !self.window_occluded {
                    self.times_covered += 1;
                }
                self.occluded = occluded;
                self.window_occluded = occluded;
                self.sync_agents_visibility();
                if occluded {
                    self.wakes
                        .redraw_armed
                        .store(false, std::sync::atomic::Ordering::SeqCst);
                } else {
                    self.redraw();
                }
            }
            WindowEvent::Resized(size) => {
                self.resize(size.width, size.height);
                #[cfg(target_os = "macos")]
                if !self.win.is_minimized_or_zero() {
                    self.draw(true);
                }
            }
            WindowEvent::ScaleFactorChanged { scale_factor, .. } => {
                self.win.set_scale_factor(scale_factor);
                if let Some(g) = &self.gfx {
                    let size = g.window.inner_size();
                    self.resize(size.width, size.height);
                    #[cfg(target_os = "macos")]
                    if !self.win.is_minimized_or_zero() {
                        self.draw(true);
                    }
                }
            }
            WindowEvent::RedrawRequested => self.draw(true),
            WindowEvent::ModifiersChanged(m) => {
                self.modifiers = m.state();
                let mods = self.mods();
                if let (Some(wall), Some(terms)) = (&mut self.wall, &self.terms) {
                    let lookup = screen_lookup(|id| terms.screen(id));
                    wall.modifiers_changed(mods, &lookup);
                }
                self.apply_effects();
            }
            WindowEvent::CursorMoved { position, .. } => {
                let sf = self.scale_factor();
                let (x, y) = (position.x / sf, position.y / sf);
                if ui_pointer {
                    return;
                }
                self.move_cursor(x, y);
            }
            WindowEvent::CursorLeft { .. } => self.cursor_left(),
            WindowEvent::MouseInput { state, button, .. } => {
                if state == ElementState::Pressed {
                    if ui_pointer {
                        return;
                    }
                    self.mouse(state, button);
                } else if button_of(button)
                    .is_some_and(|b| (self.buttons & Buttons::from_button(b).0) != 0)
                {
                    // Only releases matching an active wall press reach the wall,
                    // keeping wall drags whole without leaking UI button clicks.
                    self.mouse(state, button);
                }
            }
            WindowEvent::MouseWheel { delta, phase, .. } if !ui_pointer => self.wheel(delta, phase),
            WindowEvent::PinchGesture { delta, phase, .. } if !ui_pointer => {
                self.pinch(delta, phase)
            }
            WindowEvent::DoubleTapGesture { .. } if !ui_pointer => self.smart_zoom(),
            // Terminals on the wall sit strictly axis-aligned; two-finger rotation is a no-op.
            WindowEvent::RotationGesture { .. } => {}
            WindowEvent::HoveredFile(path) if !ui_pointer => {
                self.hovered_files.push(path);
                self.redraw();
            }
            WindowEvent::HoveredFileCancelled => {
                if !self.hovered_files.is_empty() {
                    self.hovered_files.clear();
                    self.redraw();
                }
            }
            WindowEvent::DroppedFile(path) if !ui_pointer => {
                self.hovered_files.clear();
                self.pending_dropped_files.push(path);
                self.redraw();
            }
            WindowEvent::Ime(ime) if !ui_keys => self.ime(&ime),
            WindowEvent::KeyboardInput {
                event,
                is_synthetic: false,
                ..
            } => {
                if self.win.handle_os_fullscreen_key(
                    &event,
                    self.modifiers,
                    self.gfx.as_ref().map(|g| g.window.as_ref()),
                ) {
                    return;
                }
                if !ui_keys {
                    self.key(&event, event_loop);
                }
            }
            _ => {}
        }
    }
}

/// Open the wall and run until its window closes.
pub fn run(ctx: GpuContext, opts: WallOptions) {
    let event_loop = EventLoop::<Wake>::with_user_event()
        .build()
        .expect("event loop creation failed");
    let now = Instant::now();
    let mut app = App {
        gfx: None,
        ctx,
        opts: Some(opts),
        persistent_ns: None,
        run_mode_info: None,
        proxy: event_loop.create_proxy(),
        wall: None,
        terms: None,
        agent_program: None,
        applied_stream_socket: None,
        bus_stream_unavailable_notified: false,
        skipped_legacy_ssh_targets: BTreeMap::new(),
        pending_remote_attaches: HashMap::new(),
        fleet_sync: pump::FleetHostSync::default(),
        agents: None,
        #[cfg(feature = "egui-ui")]
        agent_panel_state: wall_ui::panels::agent_view::AgentViewPanelState::new(),
        focus_ns: None,
        os_events: None,
        os_event_queue: Arc::new(std::sync::Mutex::new(std::collections::VecDeque::new())),
        runtime_config: wall_core::live_config::WallRuntimeConfig::default(),
        cli_overrides: wall_core::live_config::WallCliOverrides::default(),
        config_reloader: None,
        config_reload_pending: Arc::new(std::sync::atomic::AtomicBool::new(false)),
        config_watcher: None,
        latency: crate::latency::KeyLatency::default(),
        control: None,
        pending_shot: None,
        quit: false,
        modifiers: ModifiersState::empty(),
        cursor: Point::new(0.0, 0.0),
        buttons: 0,
        last_release: None,
        render_ids: RenderIds::default(),
        start: now,
        last_tick: now,
        animating: false,
        frames: 0,
        exit_after: None,
        #[cfg(feature = "egui-ui")]
        hud_open: std::env::var("GLYPH_WALL_HUD").is_ok_and(|v| !v.is_empty() && v != "0"),
        #[cfg(feature = "egui-ui")]
        panels: wall_ui::mount::Panels::new(),
        #[cfg(feature = "egui-ui")]
        ui_repaint_at: None,
        blink_repaint_at: None,
        key_echo_at: None,
        ui_epoch: 0,
        #[cfg(feature = "egui-ui")]
        ui_kept_for: None,
        #[cfg(feature = "egui-ui")]
        ui_rerun_at: None,
        camera_gesture_until: None,
        #[cfg(feature = "egui-ui")]
        was_over_ui: false,
        scrollback_pills: Vec::new(),
        hovered_scrollback_pill: None,
        pressed_scrollback_pill: None,
        conn_actions: Vec::new(),
        hovered_conn_action: None,
        pressed_conn_action: None,
        scrollback_snapshot: HashMap::new(),
        win: crate::window::WindowLifecycle::new(),
        termd_tick_at: None,
        pending_termd: None,
        starting_termd: false,
        occluded: false,
        window_occluded: false,
        times_covered: 0,
        agents_ignore_visibility: match pump::agents_ignore_visibility(
            std::env::var_os("GLYPH_WALL_VISIBILITY")
                .map(|v| v.to_string_lossy().into_owned())
                .as_deref(),
        ) {
            Ok(ignore) => ignore,
            Err(warning) => {
                eprintln!("{warning}");
                false
            }
        },
        wakes: Arc::new(WakeGate::default()),
        perf: crate::perf::WallPerf::from_env(),
        ime_preedit: None,
        script_ime_preedit: None,
        last_ime_area: None,
        #[cfg(target_os = "macos")]
        macos_option_as_alt: None,
        clock_offset_ms: 0.0,
        last_copied: None,
        memory_clipboard: None,
        memory_primary: None,
        last_synced_selection_clip: String::new(),
        middle_press_pos: None,
        middle_dragged: false,
        hovered_files: Vec::new(),
        pending_dropped_files: Vec::new(),
        use_memory_clipboard: std::env::var("GLYPH_WALL_CLIPBOARD")
            .is_ok_and(|v| v.eq_ignore_ascii_case("memory")),
    };
    event_loop.run_app(&mut app).expect("event loop error");
    println!("the wall drew {} frames", app.frames);
    app.perf.print_summary(app.frames);
    if app.exit_after.is_some() {
        // A counted run says what its terminals showed, as text, and where
        // the wall put them.
        if let (Some(wall), Some(terms)) = (&mut app.wall, &app.terms) {
            let described = wall.frame();
            for t in &described.terminals {
                let Some(s) = terms.screen(&t.id) else {
                    continue;
                };
                println!(
                    "--- terminal {} ({}x{}) at ({:.1}, {:.1}) z {:.1}{}",
                    t.id,
                    s.cols,
                    s.rows,
                    t.cell_origin.x,
                    t.cell_origin.y,
                    t.z,
                    if t.focused { " focused" } else { "" }
                );
                print!("{}", screen_text(s));
            }
        }
    }
}

/// What `about_to_wait` should do for a scheduled egui repaint (`ui_repaint_at`).
#[cfg(feature = "egui-ui")]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum UiRepaintAction {
    /// Not due yet (or throttled to `covered_tick` while occluded): wake at `Instant`.
    WaitUntil(Instant),
    /// Ask the window for a surface redraw and keep a fallback wake in case
    /// `RedrawRequested` is dropped while the window is covered.
    RequestRedraw {
        /// Whether to call `window.request_redraw()` now (`false` when one is
        /// already in flight and we are only holding the fallback wake).
        request: bool,
        fallback_wake: Instant,
    },
    /// Advance UI timers on the CPU without acquiring a swapchain surface.
    DrawOffscreen,
}

#[cfg(feature = "egui-ui")]
fn plan_ui_repaint(
    now: Instant,
    deadline: Instant,
    last_tick: Instant,
    occluded: bool,
    perf_enabled: bool,
    redraw_armed: bool,
    covered_tick: std::time::Duration,
) -> UiRepaintAction {
    if occluded && !perf_enabled {
        let due = deadline.max(last_tick + covered_tick);
        if now >= due {
            UiRepaintAction::DrawOffscreen
        } else {
            UiRepaintAction::WaitUntil(due)
        }
    } else if now < deadline {
        UiRepaintAction::WaitUntil(deadline)
    } else {
        // Uncovered (or perf-benchmarking): prefer a normal surface redraw and
        // keep `ui_repaint_at` armed until `draw` runs `egui`, so a transient
        // `Cst::Timeout`/`Cst::Occluded` cannot drop a live hold timer. If the
        // compositor drops `RedrawRequested` without sending `Occluded(true)`,
        // fall back to a CPU-only tick once `covered_tick` has elapsed.
        let fallback_due = (deadline + covered_tick).max(last_tick + covered_tick);
        if redraw_armed && now >= fallback_due {
            UiRepaintAction::DrawOffscreen
        } else if redraw_armed {
            UiRepaintAction::RequestRedraw {
                request: false,
                fallback_wake: fallback_due,
            }
        } else {
            UiRepaintAction::RequestRedraw {
                request: true,
                fallback_wake: fallback_due.max(now + covered_tick),
            }
        }
    }
}

#[cfg(all(test, feature = "egui-ui"))]
mod ui_repaint_tests {
    use super::*;
    use std::time::Duration;

    const TICK: Duration = Duration::from_millis(32);

    #[test]
    fn future_deadline_waits_until_deadline_when_uncovered() {
        let t0 = Instant::now();
        let deadline = t0 + Duration::from_millis(16);
        assert_eq!(
            plan_ui_repaint(t0, deadline, t0, false, false, false, TICK),
            UiRepaintAction::WaitUntil(deadline)
        );
    }

    #[test]
    fn occluded_respects_covered_tick_and_draws_offscreen_when_due() {
        let t0 = Instant::now();
        let deadline = t0 + Duration::from_millis(16);
        // Short egui hold repaint (16 ms) is throttled to covered_tick (32 ms)
        // when occluded rather than waking early or requesting a surface frame.
        assert_eq!(
            plan_ui_repaint(
                t0 + Duration::from_millis(16),
                deadline,
                t0,
                true,
                false,
                false,
                TICK,
            ),
            UiRepaintAction::WaitUntil(t0 + TICK)
        );
        // Once covered_tick elapses, advance on CPU without acquiring a surface.
        assert_eq!(
            plan_ui_repaint(t0 + TICK, deadline, t0, true, false, false, TICK),
            UiRepaintAction::DrawOffscreen
        );
        // Longer timers (e.g. 250 ms debug HUD) still wait until their own deadline.
        let hud_deadline = t0 + Duration::from_millis(250);
        assert_eq!(
            plan_ui_repaint(t0 + TICK, hud_deadline, t0, true, false, false, TICK),
            UiRepaintAction::WaitUntil(hud_deadline)
        );
    }

    #[test]
    fn occluded_perf_mode_keeps_requesting_surface_redraws() {
        let t0 = Instant::now();
        let deadline = t0 + Duration::from_millis(16);
        assert_eq!(
            plan_ui_repaint(t0 + TICK, deadline, t0, true, true, false, TICK),
            UiRepaintAction::RequestRedraw {
                request: true,
                fallback_wake: t0 + TICK + TICK,
            }
        );
    }

    #[test]
    fn uncovered_due_requests_redraw_once_and_falls_back_offscreen_when_dropped() {
        let t0 = Instant::now();
        let deadline = t0 + Duration::from_millis(16);
        // First wake at deadline requests a surface redraw with a fallback wake.
        assert_eq!(
            plan_ui_repaint(deadline, deadline, t0, false, false, false, TICK),
            UiRepaintAction::RequestRedraw {
                request: true,
                fallback_wake: deadline + TICK,
            }
        );
        // Another wake before the fallback does not spam request_redraw().
        assert_eq!(
            plan_ui_repaint(
                deadline + Duration::from_millis(5),
                deadline,
                t0,
                false,
                false,
                true,
                TICK,
            ),
            UiRepaintAction::RequestRedraw {
                request: false,
                fallback_wake: deadline + TICK,
            }
        );
        // If RedrawRequested never arrives by the fallback, advance on CPU.
        assert_eq!(
            plan_ui_repaint(deadline + TICK, deadline, t0, false, false, true, TICK),
            UiRepaintAction::DrawOffscreen
        );
    }

    #[test]
    fn overdue_uncovered_deadline_never_schedules_past_fallback_wake() {
        let t0 = Instant::now();
        let deadline = t0 + Duration::from_millis(16);
        let late = t0 + Duration::from_millis(100);
        match plan_ui_repaint(late, deadline, t0, false, false, false, TICK) {
            UiRepaintAction::RequestRedraw {
                request: true,
                fallback_wake,
            } => assert!(fallback_wake > late),
            other => panic!("expected RequestRedraw with future fallback, got {other:?}"),
        }
    }
}
