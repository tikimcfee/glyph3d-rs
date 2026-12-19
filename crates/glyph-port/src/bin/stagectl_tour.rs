//! Pure-Rust interactive Stage walkthrough (`stagectl tour [--step N]`).
//!
//! Pushes a single declarative Tier-3a `UiTemplate` card (`id = "stage-tour"`) onto the running
//! Stage compositor, subscribes to [`WmEvent`]s (`TemplateClicked`, `OverviewChanged`,
//! `ProjectionChanged`, `FocusChanged`, `TemplateUpdated`), walks 6 concise live steps without
//! ever killing or disturbing existing user terminals, and removes the card cleanly on `[Close]`,
//! `[Finish]`, EOF, or `SIGINT`/`SIGTERM`.

#[cfg(not(unix))]
use std::io::Write;
#[cfg(not(unix))]
use std::path::Path;
#[cfg(not(unix))]
use std::process::ExitCode;

use glyph_port::{ControlCommand, WmEvent};
use glyph_wm::WmAction;

#[cfg(unix)]
use super::{read_bounded_line, send_one_request, CONTROL_IO_TIMEOUT};
use super::{EXIT_ERR, EXIT_OK};

/// Template ID owned by `stagectl tour`.
pub(crate) const TOUR_TEMPLATE_ID: &str = "stage-tour";
/// Hit-box ID for the `[Try It]` action button.
pub(crate) const HIT_TRY: &str = "tour:try";
/// Hit-box ID for the `[Back]` step button.
pub(crate) const HIT_BACK: &str = "tour:back";
/// Hit-box ID for the `[Next]` / `[Finish]` step button.
pub(crate) const HIT_NEXT: &str = "tour:next";
/// Hit-box ID for `[Close]` (matched natively by Stage's `press_template`).
pub(crate) const HIT_CLOSE: &str = "close_template:stage-tour";
/// Total number of walkthrough steps.
pub(crate) const TOUR_STEP_COUNT: usize = 6;
/// Fixed width of the anchored HUD tour card (logical px).
const TOUR_CARD_WIDTH: f32 = 480.0;
/// Horizontal padding inside the tour card (logical px).
const TOUR_CARD_PAD_X: f32 = 14.0;
/// Usable inner width inside the tour card (logical px).
const TOUR_CARD_INNER_W: f32 = TOUR_CARD_WIDTH - 2.0 * TOUR_CARD_PAD_X;
const TOUR_HEADER_FONT_PX: f32 = 13.0;
const TOUR_BODY_FONT_PX: f32 = 12.0;
const TOUR_STATUS_FONT_PX: f32 = 11.0;
const TOUR_BTN_FONT_PX: f32 = 11.0;
const TOUR_BTN_PAD_X: f32 = 8.0;
const TOUR_BTN_GAP: f32 = 6.0;

/// Definition of one interactive tour step.
#[derive(Clone, Copy, Debug)]
pub(crate) struct TourStep {
    pub(crate) number: usize,
    pub(crate) title: &'static str,
    pub(crate) lines: &'static [&'static str],
    pub(crate) try_label: &'static str,
}

pub(crate) const TOUR_STEPS: [TourStep; TOUR_STEP_COUNT] = [
    TourStep {
        number: 1,
        title: "Groups & Fleet",
        lines: &[
            "Live g3d-termd namespaces appear as Groups in the Dock",
            "(Mod+B), across local and linked fleet hosts.",
            "Click any terminal to jump or re-open; offline groups",
            "keep their last screen until they reconnect.",
        ],
        try_label: "Show Dock",
    },
    TourStep {
        number: 2,
        title: "Splits & CWD",
        lines: &[
            "Mod+T opens a terminal; Mod+D splits right and",
            "Mod+Shift+D splits down inside the current viewport.",
            "Splits inherit the focused terminal's CWD and revert",
            "the column cleanly when closed.",
        ],
        try_label: "Split Commands",
    },
    TourStep {
        number: 3,
        title: "Fit-All & 3D Camera",
        lines: &[
            "Mod+O opens Overview, Mod+G fits all columns at once,",
            "and Mod+3 tilts into 3D Perspective (Alt+Drag orbits,",
            "Alt+Wheel zooms, Mod+0 resets). Try Mod+G or Mod+3!",
        ],
        try_label: "Toggle Fit-All",
    },
    TourStep {
        number: 4,
        title: "Hide vs 2-Step Kill",
        lines: &[
            "Mod+W hides a terminal window while keeping its PTY",
            "alive under GROUPS in the Dock so nothing is lost.",
            "Mod+X twice in 3 s arms hazard stripes to permanently",
            "kill it; group stop also requires 2 steps.",
        ],
        try_label: "Show Minimap",
    },
    TourStep {
        number: 5,
        title: "Fuzzy Settings & In-App Guide",
        lines: &[
            "Mod+, opens floating Settings with fuzzy search across",
            "all 4 tabs and a live 4-modifier keybind recorder.",
            "Esc steps back cleanly (recorder -> search -> Settings).",
            "Open the full Markdown Guide anytime from Mod+K.",
        ],
        try_label: "Open Settings",
    },
    TourStep {
        number: 6,
        title: "CLI & Agent Driving",
        lines: &[
            "Stage auto-binds control-<group>.sock and exports",
            "GLYPH_STAGE_SOCKET into spawned terminals and apps.",
            "Drive Stage from any shell or agent with stagectl:",
            "tree | wm | spawn term --split v | attach | agent stage",
        ],
        try_label: "Open Guide",
    },
];

/// Side effects requested by [`TourState`] transitions.
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct TourEffects {
    /// Commands to send to Stage (non-destructive, never kills user terminals).
    pub(crate) commands: Vec<ControlCommand>,
    /// Whether the tour template card should be re-pushed with updated state.
    pub(crate) refresh_card: bool,
    /// Whether the tour session has finished and should exit cleanly.
    pub(crate) done: bool,
}

impl TourEffects {
    const fn none() -> Self {
        Self {
            commands: Vec::new(),
            refresh_card: false,
            done: false,
        }
    }
}

/// Pure, testable state machine for the interactive tour.
#[derive(Clone, Debug)]
pub(crate) struct TourState {
    step_idx: usize,
    status: String,
    tried_current: bool,
    /// Tracks whether `[Try It]` on step 3 toggled overview on so leaving restores it cleanly.
    overview_toggled_by_tour: bool,
    /// Tracks whether `[Try It]` on step 5 opened Settings so leaving can close it cleanly.
    settings_opened_by_tour: bool,
}

impl TourState {
    /// Create a tour starting at 1-based `start_step` (clamped to `1..=TOUR_STEP_COUNT`).
    #[must_use]
    pub(crate) fn new(start_step: usize) -> Self {
        let clamped = start_step.clamp(1, TOUR_STEP_COUNT);
        Self {
            step_idx: clamped - 1,
            status: "Click Try It, press the keys, or click Next.".to_owned(),
            tried_current: false,
            overview_toggled_by_tour: false,
            settings_opened_by_tour: false,
        }
    }

    #[must_use]
    pub(crate) const fn step(&self) -> &'static TourStep {
        &TOUR_STEPS[self.step_idx]
    }

    #[must_use]
    pub(crate) const fn step_number(&self) -> usize {
        self.step_idx + 1
    }

    #[cfg(test)]
    #[must_use]
    pub(crate) fn status(&self) -> &str {
        &self.status
    }

    #[must_use]
    pub(crate) fn is_last_step(&self) -> bool {
        self.step_idx + 1 >= TOUR_STEP_COUNT
    }

    /// Build the Tier-3a `UiTemplate` JSON for the current step.
    #[must_use]
    pub(crate) fn template_json(&self) -> serde_json::Value {
        let step = self.step();
        let mut children: Vec<serde_json::Value> = Vec::new();

        // Header row: step badge + close chip.
        children.push(serde_json::json!({
            "kind": "box",
            "id": "tour_header",
            "flow": "Row",
            "align": "Center",
            "width": { "Fill": { "weight": 1.0 } },
            "gap": 8.0,
            "children": [
                {
                    "kind": "text",
                    "text": format!("STEP {}/{}  {}", step.number, TOUR_STEP_COUNT, step.title),
                    "color": "$theme.accent",
                    "font_px": TOUR_HEADER_FONT_PX,
                },
                {
                    "kind": "spacer",
                    "width": { "Fill": { "weight": 1.0 } },
                },
                {
                    "kind": "box",
                    "id": "tour_close_x",
                    "padding": { "top": 2.0, "right": 7.0, "bottom": 2.0, "left": 7.0 },
                    "bg": "$theme.bg_raised",
                    "border": "$theme.border_subtle",
                    "border_width": 1.0,
                    "radius": 4.0,
                    "hit_id": HIT_CLOSE,
                    "children": [
                        {
                            "kind": "text",
                            "text": "x",
                            "color": "$theme.text_muted",
                            "font_px": TOUR_BTN_FONT_PX,
                        }
                    ]
                }
            ]
        }));

        // Step progress bar.
        children.push(serde_json::json!({
            "kind": "bar",
            "id": "tour_progress",
            "value": step.number.to_string(),
            "max": TOUR_STEP_COUNT.to_string(),
            "width": TOUR_CARD_INNER_W,
            "height": 4.0,
            "fill": "$theme.accent",
            "track": "$theme.bg_raised",
            "radius": 2.0,
        }));

        // Body lines.
        let mut body_children = Vec::with_capacity(step.lines.len());
        for line in step.lines {
            body_children.push(serde_json::json!({
                "kind": "text",
                "text": line,
                "color": "$theme.text_primary",
                "font_px": TOUR_BODY_FONT_PX,
                "max_width": TOUR_CARD_INNER_W,
            }));
        }
        children.push(serde_json::json!({
            "kind": "box",
            "id": "tour_body",
            "flow": "Column",
            "gap": 3.0,
            "children": body_children,
        }));

        // Status feedback line.
        children.push(serde_json::json!({
            "kind": "text",
            "id": "tour_status",
            "text": self.status,
            "color": if self.tried_current { "$theme.ok" } else { "$theme.text_muted" },
            "font_px": TOUR_STATUS_FONT_PX,
            "max_width": TOUR_CARD_INNER_W,
        }));

        // Action buttons row.
        let mut buttons = vec![tour_button(
            "tour_btn_try",
            &format!("[Try It: {}]", step.try_label),
            HIT_TRY,
            "$theme.bg_raised",
            "$theme.accent",
            "$theme.text_primary",
        )];
        if self.step_idx > 0 {
            buttons.push(tour_button(
                "tour_btn_back",
                "[Back]",
                HIT_BACK,
                "$theme.bg_raised",
                "$theme.border_subtle",
                "$theme.text_primary",
            ));
        }
        buttons.push(tour_button(
            "tour_btn_next",
            if self.is_last_step() {
                "[Finish]"
            } else {
                "[Next]"
            },
            HIT_NEXT,
            "$theme.bg_selected",
            "$theme.border_focused",
            "$theme.text_primary",
        ));
        buttons.push(tour_button(
            "tour_btn_close",
            "[Close]",
            HIT_CLOSE,
            "$theme.bg_raised",
            "$theme.border_subtle",
            "$theme.text_muted",
        ));

        children.push(serde_json::json!({
            "kind": "box",
            "id": "tour_actions",
            "flow": "Row",
            "align": "Center",
            "gap": TOUR_BTN_GAP,
            "children": buttons,
        }));

        serde_json::json!({
            "id": TOUR_TEMPLATE_ID,
            "title": "Stage Interactive Tour",
            "anchor": "top_right",
            "offset": [16.0, 48.0],
            "width": { "Fixed": TOUR_CARD_WIDTH },
            "root": {
                "kind": "box",
                "id": "tour_card",
                "flow": "Column",
                "width": { "Fixed": TOUR_CARD_WIDTH },
                "padding": {
                    "top": 12.0,
                    "right": TOUR_CARD_PAD_X,
                    "bottom": 12.0,
                    "left": TOUR_CARD_PAD_X,
                },
                "gap": 8.0,
                "bg": "$theme.bg_panel",
                "border": "$theme.border_focused",
                "border_width": 1.5,
                "radius": 10.0,
                "children": children,
            }
        })
    }

    /// Commands needed to tidy up any transient tour UI before switching steps or exiting.
    fn leave_step_cleanup(&mut self) -> Vec<ControlCommand> {
        let mut cmds = Vec::new();
        if self.overview_toggled_by_tour {
            self.overview_toggled_by_tour = false;
            cmds.push(ControlCommand::Dispatch {
                action: WmAction::ToggleOverview,
            });
            cmds.push(ControlCommand::ResetCamera);
        }
        if self.settings_opened_by_tour {
            self.settings_opened_by_tour = false;
            cmds.push(ControlCommand::SetSettingsWindow {
                open: false,
                tab: None,
            });
        }
        cmds
    }

    /// Cleanup commands to run when the tour terminates (always removes the tour card).
    pub(crate) fn shutdown_commands(&mut self) -> Vec<ControlCommand> {
        let mut cmds = self.leave_step_cleanup();
        cmds.push(ControlCommand::RemoveTemplate {
            id: TOUR_TEMPLATE_ID.to_owned(),
        });
        cmds
    }

    /// Process one incoming [`WmEvent`] and return the resulting commands & card refresh flag.
    pub(crate) fn handle_event(&mut self, event: &WmEvent) -> TourEffects {
        match event {
            WmEvent::TemplateUpdated { id, active: false } if id == TOUR_TEMPLATE_ID => {
                let commands = self.leave_step_cleanup();
                TourEffects {
                    commands,
                    refresh_card: false,
                    done: true,
                }
            }
            WmEvent::TemplateClicked { id, hit_id } if id == TOUR_TEMPLATE_ID => {
                self.handle_click(hit_id)
            }
            WmEvent::OverviewChanged { overview, .. } => {
                if self.step_number() == 3 {
                    if !overview {
                        self.overview_toggled_by_tour = false;
                    }
                    self.tried_current = true;
                    self.status = if *overview {
                        "Overview active! Press Mod+O or Mod+G again to return.".to_owned()
                    } else {
                        "Back to normal strip view. Try Mod+3 for 3D Perspective!".to_owned()
                    };
                    TourEffects {
                        commands: Vec::new(),
                        refresh_card: true,
                        done: false,
                    }
                } else {
                    TourEffects::none()
                }
            }
            WmEvent::ProjectionChanged { projection, .. } => {
                if self.step_number() == 3 {
                    self.tried_current = true;
                    self.status = format!(
                        "Camera switched to {projection:?}! Drag with Alt+Left or press Mod+0."
                    );
                    TourEffects {
                        commands: Vec::new(),
                        refresh_card: true,
                        done: false,
                    }
                } else {
                    TourEffects::none()
                }
            }
            WmEvent::FocusChanged { window: Some(win) } => {
                if matches!(self.step_number(), 1 | 2 | 4) {
                    self.status = format!(
                        "Focused window {} — click Try It or Next when ready.",
                        win.0
                    );
                    TourEffects {
                        commands: Vec::new(),
                        refresh_card: true,
                        done: false,
                    }
                } else {
                    TourEffects::none()
                }
            }
            _ => TourEffects::none(),
        }
    }

    fn handle_click(&mut self, hit_id: &str) -> TourEffects {
        match hit_id {
            HIT_TRY => self.trigger_try_it(),
            HIT_BACK => {
                if self.step_idx == 0 {
                    return TourEffects::none();
                }
                let commands = self.leave_step_cleanup();
                self.step_idx -= 1;
                self.tried_current = false;
                self.status = "Click Try It, press the keys, or click Next.".to_owned();
                TourEffects {
                    commands,
                    refresh_card: true,
                    done: false,
                }
            }
            HIT_NEXT => {
                if self.is_last_step() {
                    let commands = self.shutdown_commands();
                    TourEffects {
                        commands,
                        refresh_card: false,
                        done: true,
                    }
                } else {
                    let commands = self.leave_step_cleanup();
                    self.step_idx += 1;
                    self.tried_current = false;
                    self.status = "Click Try It, press the keys, or click Next.".to_owned();
                    TourEffects {
                        commands,
                        refresh_card: true,
                        done: false,
                    }
                }
            }
            HIT_CLOSE => {
                let commands = self.shutdown_commands();
                TourEffects {
                    commands,
                    refresh_card: false,
                    done: true,
                }
            }
            _ => TourEffects::none(),
        }
    }

    fn trigger_try_it(&mut self) -> TourEffects {
        self.tried_current = true;
        let commands = match self.step_number() {
            1 => {
                self.status = "Dock expanded — inspect live GROUPS and OTHER WINDOWS.".to_owned();
                vec![ControlCommand::PatchConfig {
                    patch: serde_json::json!({ "dock": { "collapsed": false } }),
                    persist: false,
                }]
            }
            2 => {
                self.status = "Palette filtered to Split commands (press Esc to close).".to_owned();
                vec![ControlCommand::TogglePalette {
                    prefix: Some("Split Terminal".to_owned()),
                }]
            }
            3 => {
                self.overview_toggled_by_tour = !self.overview_toggled_by_tour;
                self.status = if self.overview_toggled_by_tour {
                    "Fit-All active! Click Try It again or Next to restore.".to_owned()
                } else {
                    "Returned from Fit-All Overview.".to_owned()
                };
                vec![ControlCommand::Dispatch {
                    action: WmAction::ToggleFitAllOverview,
                }]
            }
            4 => {
                self.status = "Minimap shown — workspace strip visible, PTYs untouched.".to_owned();
                vec![ControlCommand::PatchConfig {
                    patch: serde_json::json!({ "dock": { "minimap_visible": true } }),
                    persist: false,
                }]
            }
            5 => {
                self.settings_opened_by_tour = !self.settings_opened_by_tour;
                self.status = if self.settings_opened_by_tour {
                    "Settings open — type to fuzzy-search all 4 tabs!".to_owned()
                } else {
                    "Settings closed.".to_owned()
                };
                vec![ControlCommand::SetSettingsWindow {
                    open: self.settings_opened_by_tour,
                    tab: None,
                }]
            }
            6 => {
                self.status = "Guide opened to CLI, Agents & Tour. Click Finish!".to_owned();
                vec![ControlCommand::SetGuideWindow {
                    open: true,
                    section: Some("CLI, Agents & Tour".to_owned()),
                }]
            }
            _ => Vec::new(),
        };
        TourEffects {
            commands,
            refresh_card: true,
            done: false,
        }
    }
}

fn tour_button(
    id: &str,
    label: &str,
    hit_id: &str,
    bg: &str,
    border: &str,
    fg: &str,
) -> serde_json::Value {
    serde_json::json!({
        "kind": "box",
        "id": id,
        "padding": { "top": 4.0, "right": TOUR_BTN_PAD_X, "bottom": 4.0, "left": TOUR_BTN_PAD_X },
        "bg": bg,
        "border": border,
        "border_width": 1.0,
        "radius": 5.0,
        "hit_id": hit_id,
        "children": [
            {
                "kind": "text",
                "text": label,
                "color": fg,
                "font_px": TOUR_BTN_FONT_PX,
            }
        ]
    })
}

#[cfg(unix)]
mod unix_runner {
    use std::io::{BufReader, Write};
    use std::os::fd::AsRawFd;
    use std::os::unix::net::UnixStream;
    use std::path::Path;
    use std::process::ExitCode;
    use std::sync::atomic::{AtomicBool, Ordering};

    use glyph_port::{decode_response, encode_line, ControlCommand, ControlRequest, WmEvent};

    use super::{
        read_bounded_line, send_one_request, TourState, CONTROL_IO_TIMEOUT, EXIT_ERR, EXIT_OK,
        TOUR_STEP_COUNT,
    };

    static TOUR_INTERRUPTED: AtomicBool = AtomicBool::new(false);

    extern "C" fn on_tour_signal(_sig: libc::c_int) {
        TOUR_INTERRUPTED.store(true, Ordering::SeqCst);
    }

    fn install_signal_handlers() {
        TOUR_INTERRUPTED.store(false, Ordering::SeqCst);
        // SAFETY: `on_tour_signal` only performs an async-signal-safe atomic store.
        // Leaving `SA_RESTART` clear ensures `poll(2)` wakes with `EINTR` immediately on Ctrl+C.
        unsafe {
            let mut sa: libc::sigaction = std::mem::zeroed();
            sa.sa_sigaction = on_tour_signal as *const () as usize;
            sa.sa_flags = 0;
            libc::sigaction(libc::SIGINT, &sa, std::ptr::null_mut());
            libc::sigaction(libc::SIGTERM, &sa, std::ptr::null_mut());
        }
    }

    /// Connect and subscribe to Stage's `WmEvent` stream, returning the reader positioned right
    /// after the `SubscribeEvents` acknowledgement.
    pub(crate) fn open_event_stream(socket: &Path) -> Result<BufReader<UnixStream>, String> {
        let expected_uid = local_sock::current_euid();
        local_sock::check_socket_parent(socket, expected_uid)
            .map_err(|e| format!("refusing control socket {}: {e}", socket.display()))?;
        let mut stream = UnixStream::connect(socket)
            .map_err(|e| format!("failed connecting to {}: {e}", socket.display()))?;
        local_sock::verify_peer_uid(&stream, expected_uid)
            .map_err(|e| format!("refusing control socket peer {}: {e}", socket.display()))?;
        let _ = stream.set_write_timeout(Some(CONTROL_IO_TIMEOUT));
        let read_stream = stream
            .try_clone()
            .map_err(|e| format!("failed cloning control socket: {e}"))?;
        let _ = read_stream.set_read_timeout(Some(CONTROL_IO_TIMEOUT));
        let mut reader = BufReader::new(read_stream);

        let req = ControlRequest {
            id: 1,
            command: ControlCommand::SubscribeEvents,
        };
        let line = encode_line(&req).map_err(|e| format!("encode SubscribeEvents: {e}"))?;
        stream
            .write_all(line.as_bytes())
            .and_then(|()| stream.flush())
            .map_err(|e| format!("send SubscribeEvents: {e}"))?;
        let ack_line = read_bounded_line(&mut reader)?
            .ok_or_else(|| "control socket closed before SubscribeEvents ack".to_owned())?;
        let ack =
            decode_response(&ack_line).map_err(|e| format!("invalid SubscribeEvents ack: {e}"))?;
        if !ack.ok {
            return Err(ack
                .error
                .unwrap_or_else(|| "SubscribeEvents rejected".to_owned()));
        }
        let _ = reader.get_ref().set_read_timeout(None);
        Ok(reader)
    }

    /// Poll `fd` until readable or interrupted by `SIGINT`/`SIGTERM`.
    fn wait_readable_or_signal(fd: libc::c_int) -> Result<bool, String> {
        loop {
            if TOUR_INTERRUPTED.load(Ordering::Acquire) {
                return Ok(false);
            }
            let mut pfd = libc::pollfd {
                fd,
                events: libc::POLLIN,
                revents: 0,
            };
            // SAFETY: `pfd` is a valid stack `pollfd` holding a live socket fd.
            let rc = unsafe { libc::poll(&mut pfd, 1, -1) };
            if rc < 0 {
                let err = std::io::Error::last_os_error();
                if err.kind() == std::io::ErrorKind::Interrupted {
                    if TOUR_INTERRUPTED.load(Ordering::Acquire) {
                        return Ok(false);
                    }
                    continue;
                }
                return Err(format!("poll failed on control stream: {err}"));
            }
            if TOUR_INTERRUPTED.load(Ordering::Acquire) {
                return Ok(false);
            }
            if pfd.revents & (libc::POLLIN | libc::POLLHUP | libc::POLLERR | libc::POLLNVAL) != 0 {
                return Ok(true);
            }
        }
    }

    pub(crate) fn run_tour<W1: Write, W2: Write>(
        socket: &Path,
        start_step: usize,
        stdout: &mut W1,
        stderr: &mut W2,
    ) -> ExitCode {
        install_signal_handlers();

        let mut reader = match open_event_stream(socket) {
            Ok(r) => r,
            Err(e) => {
                let _ = writeln!(stderr, "error: {e}");
                return ExitCode::from(EXIT_ERR);
            }
        };

        let mut state = TourState::new(start_step);
        if let Err(e) = send_one_request(
            socket,
            ControlCommand::UpsertTemplate {
                template: state.template_json(),
            },
        ) {
            let _ = writeln!(stderr, "error: failed installing tour card: {e}");
            return ExitCode::from(EXIT_ERR);
        }

        let _ = writeln!(
            stdout,
            "Stage interactive tour active (step {}/{} — {}). Click card buttons in Stage or press Ctrl+C to finish.",
            state.step_number(),
            TOUR_STEP_COUNT,
            state.step().title,
        );
        let _ = stdout.flush();

        let mut cleaned_up = false;
        let stream_fd = reader.get_ref().as_raw_fd();
        loop {
            // Drain buffered bytes in BufReader before blocking in poll(2).
            let has_buffered = !reader.buffer().is_empty();
            if !has_buffered {
                match wait_readable_or_signal(stream_fd) {
                    Ok(true) => {}
                    Ok(false) => break,
                    Err(e) => {
                        let _ = writeln!(stderr, "error: {e}");
                        break;
                    }
                }
            }
            let line = match read_bounded_line(&mut reader) {
                Ok(Some(l)) => l,
                Ok(None) => break,
                Err(e) => {
                    if !TOUR_INTERRUPTED.load(Ordering::Acquire) {
                        let _ = writeln!(stderr, "error: {e}");
                    }
                    break;
                }
            };
            let trimmed = line.trim();
            if trimmed.is_empty() {
                continue;
            }
            let Ok(event) = serde_json::from_str::<WmEvent>(trimmed) else {
                continue;
            };
            let effects = state.handle_event(&event);
            for cmd in effects.commands {
                if let Err(e) = send_one_request(socket, cmd) {
                    let _ = writeln!(stderr, "warning: tour command failed: {e}");
                }
            }
            if effects.done {
                cleaned_up = true;
                break;
            }
            if effects.refresh_card {
                if let Err(e) = send_one_request(
                    socket,
                    ControlCommand::UpsertTemplate {
                        template: state.template_json(),
                    },
                ) {
                    let _ = writeln!(stderr, "error: failed updating tour card: {e}");
                    break;
                }
            }
        }

        if !cleaned_up {
            for cmd in state.shutdown_commands() {
                let _ = send_one_request(socket, cmd);
            }
        }
        let _ = writeln!(stdout, "Stage tour closed.");
        ExitCode::from(EXIT_OK)
    }
}

#[cfg(unix)]
pub(crate) use unix_runner::{open_event_stream, run_tour};

#[cfg(not(unix))]
pub(crate) fn run_tour<W1: Write, W2: Write>(
    _socket: &Path,
    _start_step: usize,
    _stdout: &mut W1,
    stderr: &mut W2,
) -> ExitCode {
    let _ = writeln!(
        stderr,
        "error: stagectl tour requires Unix domain sockets (unsupported on this platform)"
    );
    ExitCode::from(EXIT_ERR)
}

#[cfg(test)]
mod tests {
    use glyph_wm::{CameraProjection, OutputId, WindowId};

    use super::*;

    #[test]
    fn tour_starts_clamped_and_steps_forward_and_back_cleanly() {
        let mut t = TourState::new(0);
        assert_eq!(t.step_number(), 1);
        assert!(!t.is_last_step());

        // Back on step 1 is a no-op.
        let back = t.handle_event(&WmEvent::TemplateClicked {
            id: TOUR_TEMPLATE_ID.to_owned(),
            hit_id: HIT_BACK.to_owned(),
        });
        assert!(!back.refresh_card && !back.done);
        assert_eq!(t.step_number(), 1);

        // Step all the way through step 6.
        for expected in 2..=TOUR_STEP_COUNT {
            let ev = t.handle_event(&WmEvent::TemplateClicked {
                id: TOUR_TEMPLATE_ID.to_owned(),
                hit_id: HIT_NEXT.to_owned(),
            });
            assert!(ev.refresh_card && !ev.done);
            assert_eq!(t.step_number(), expected);
        }
        assert!(t.is_last_step());

        // Clicking Next (`[Finish]`) on the final step finishes and removes the template.
        let finish = t.handle_event(&WmEvent::TemplateClicked {
            id: TOUR_TEMPLATE_ID.to_owned(),
            hit_id: HIT_NEXT.to_owned(),
        });
        assert!(finish.done);
        assert!(finish.commands.iter().any(|c| matches!(
            c,
            ControlCommand::RemoveTemplate { id } if id == TOUR_TEMPLATE_ID
        )));
    }

    #[test]
    fn tour_try_it_commands_never_kill_or_close_user_terminals() {
        for step in 1..=TOUR_STEP_COUNT {
            let mut t = TourState::new(step);
            let eff = t.handle_event(&WmEvent::TemplateClicked {
                id: TOUR_TEMPLATE_ID.to_owned(),
                hit_id: HIT_TRY.to_owned(),
            });
            assert!(eff.refresh_card && !eff.done);
            assert!(
                !eff.commands.is_empty(),
                "step {step} Try It should dispatch a live demo command"
            );
            for cmd in &eff.commands {
                assert!(
                    !matches!(
                        cmd,
                        ControlCommand::KillApp { .. }
                            | ControlCommand::StopGroup { .. }
                            | ControlCommand::Dispatch {
                                action: WmAction::CloseFocused | WmAction::CloseWindow(_)
                            }
                    ),
                    "tour step {step} must never kill or close user windows: {cmd:?}"
                );
            }
            // Shutdown cleans up any transient UI and always removes the tour card.
            let cleanup = t.shutdown_commands();
            assert!(cleanup.iter().any(|c| matches!(
                c,
                ControlCommand::RemoveTemplate { id } if id == TOUR_TEMPLATE_ID
            )));
        }
    }

    #[test]
    fn tour_reacts_to_live_wm_events_and_external_close() {
        let mut t = TourState::new(3);
        let ov = t.handle_event(&WmEvent::OverviewChanged {
            output: OutputId(1),
            overview: true,
        });
        assert!(ov.refresh_card && !ov.done);
        assert!(t.status().contains("Overview active"));

        let proj = t.handle_event(&WmEvent::ProjectionChanged {
            output: OutputId(1),
            projection: CameraProjection::Perspective,
        });
        assert!(proj.refresh_card && !proj.done);
        assert!(t.status().contains("Perspective"));

        // Clicking unrelated template ids is ignored.
        let other = t.handle_event(&WmEvent::TemplateClicked {
            id: "other-card".to_owned(),
            hit_id: HIT_NEXT.to_owned(),
        });
        assert!(!other.refresh_card && !other.done);

        // External close via `close_template:stage-tour` (`TemplateUpdated { active: false }`) ends tour.
        let closed = t.handle_event(&WmEvent::TemplateUpdated {
            id: TOUR_TEMPLATE_ID.to_owned(),
            active: false,
        });
        assert!(closed.done);

        // Step 1 reacts cleanly to FocusChanged.
        let mut t1 = TourState::new(1);
        let focused = t1.handle_event(&WmEvent::FocusChanged {
            window: Some(WindowId(42)),
        });
        assert!(focused.refresh_card && t1.status().contains("42"));

        // Step 3 Try It preserves overview_toggled_by_tour across its own OverviewChanged(true)
        // echo, and clears it if the user exits overview manually.
        let mut t3 = TourState::new(3);
        let _ = t3.handle_event(&WmEvent::TemplateClicked {
            id: TOUR_TEMPLATE_ID.to_owned(),
            hit_id: HIT_TRY.to_owned(),
        });
        let _ = t3.handle_event(&WmEvent::OverviewChanged {
            output: OutputId(1),
            overview: true,
        });
        let leave = t3.handle_event(&WmEvent::TemplateClicked {
            id: TOUR_TEMPLATE_ID.to_owned(),
            hit_id: HIT_NEXT.to_owned(),
        });
        assert!(
            leave
                .commands
                .iter()
                .any(|c| matches!(c, ControlCommand::ResetCamera)),
            "leaving step 3 after tour-triggered Fit-All should reset camera"
        );
    }

    #[test]
    fn every_tour_step_template_has_valid_structure_and_hit_ids() {
        for step in 1..=TOUR_STEP_COUNT {
            let t = TourState::new(step);
            let tpl = t.template_json();
            assert_eq!(tpl["id"], TOUR_TEMPLATE_ID);
            assert_eq!(tpl["anchor"], "top_right");
            assert_eq!(tpl["root"]["kind"], "box");
            assert_eq!(tpl["root"]["flow"], "Column");
            let text = tpl.to_string();
            assert!(text.contains(HIT_TRY));
            assert!(text.contains(HIT_NEXT));
            assert!(text.contains(HIT_CLOSE));
            if step > 1 {
                assert!(text.contains(HIT_BACK));
            }
            assert!(
                text.len() < 4096,
                "step {step} template JSON should stay compact ({} bytes)",
                text.len()
            );
        }
    }

    #[test]
    fn leaving_step_2_after_try_it_does_not_reopen_command_palette() {
        let mut t = TourState::new(2);
        let try_eff = t.handle_event(&WmEvent::TemplateClicked {
            id: TOUR_TEMPLATE_ID.to_owned(),
            hit_id: HIT_TRY.to_owned(),
        });
        assert!(matches!(
            try_eff.commands.as_slice(),
            [ControlCommand::TogglePalette { prefix: Some(_) }]
        ));

        // User presses Esc to dismiss palette before clicking Next/Close — leaving Step 2 must
        // NOT send `TogglePalette { prefix: None }`, which would re-open the dismissed palette.
        let next_eff = t.handle_event(&WmEvent::TemplateClicked {
            id: TOUR_TEMPLATE_ID.to_owned(),
            hit_id: HIT_NEXT.to_owned(),
        });
        assert!(
            !next_eff
                .commands
                .iter()
                .any(|c| matches!(c, ControlCommand::TogglePalette { .. })),
            "leaving step 2 must never toggle palette back open: {:?}",
            next_eff.commands
        );

        let mut t2 = TourState::new(2);
        let _ = t2.handle_event(&WmEvent::TemplateClicked {
            id: TOUR_TEMPLATE_ID.to_owned(),
            hit_id: HIT_TRY.to_owned(),
        });
        let shutdown = t2.shutdown_commands();
        assert!(
            !shutdown
                .iter()
                .any(|c| matches!(c, ControlCommand::TogglePalette { .. })),
            "shutting down from step 2 must never toggle palette back open: {shutdown:?}"
        );
    }

    #[test]
    fn every_tour_step_fits_within_card_inner_width() {
        // Matches `glyph_ui::draw::approx_text_width` (`TEXT_ADVANCE = 0.6`).
        let text_w = |s: &str, px: f32| (s.chars().count() as f32) * px * 0.6;
        let btn_w = |label: &str| text_w(label, TOUR_BTN_FONT_PX) + 2.0 * TOUR_BTN_PAD_X;

        for step_num in 1..=TOUR_STEP_COUNT {
            let mut t = TourState::new(step_num);
            let step = t.step();

            // Header row: badge + gap + [x] chip.
            let header = format!("STEP {}/{}  {}", step.number, TOUR_STEP_COUNT, step.title);
            let header_row_w =
                text_w(&header, TOUR_HEADER_FONT_PX) + 8.0 + text_w("x", TOUR_BTN_FONT_PX) + 14.0;
            assert!(
                header_row_w <= TOUR_CARD_INNER_W,
                "step {step_num} header overflows: {header_row_w:.1} > {TOUR_CARD_INNER_W}"
            );

            // Body lines.
            for (idx, line) in step.lines.iter().enumerate() {
                let w = text_w(line, TOUR_BODY_FONT_PX);
                assert!(
                    w <= TOUR_CARD_INNER_W,
                    "step {step_num} body line {idx} overflows ({w:.1} > {TOUR_CARD_INNER_W}): {line:?}"
                );
            }

            // Button row.
            let mut button_labels = vec![format!("[Try It: {}]", step.try_label)];
            if step_num > 1 {
                button_labels.push("[Back]".to_owned());
            }
            button_labels.push(if t.is_last_step() {
                "[Finish]".to_owned()
            } else {
                "[Next]".to_owned()
            });
            button_labels.push("[Close]".to_owned());
            let buttons_w: f32 = button_labels.iter().map(|l| btn_w(l)).sum::<f32>()
                + TOUR_BTN_GAP * (button_labels.len().saturating_sub(1) as f32);
            assert!(
                buttons_w <= TOUR_CARD_INNER_W,
                "step {step_num} button row overflows ({buttons_w:.1} > {TOUR_CARD_INNER_W}): {button_labels:?}"
            );

            // Initial, Try-It, and live-event status strings.
            let check_status = |label: &str, status: &str| {
                let w = text_w(status, TOUR_STATUS_FONT_PX);
                assert!(
                    w <= TOUR_CARD_INNER_W,
                    "step {step_num} {label} status overflows ({w:.1} > {TOUR_CARD_INNER_W}): {status:?}"
                );
            };
            check_status("initial", t.status());
            let _ = t.handle_event(&WmEvent::TemplateClicked {
                id: TOUR_TEMPLATE_ID.to_owned(),
                hit_id: HIT_TRY.to_owned(),
            });
            check_status("try_it", t.status());
            let _ = t.handle_event(&WmEvent::OverviewChanged {
                output: OutputId(1),
                overview: true,
            });
            check_status("overview_on", t.status());
            let _ = t.handle_event(&WmEvent::OverviewChanged {
                output: OutputId(1),
                overview: false,
            });
            check_status("overview_off", t.status());
            let _ = t.handle_event(&WmEvent::ProjectionChanged {
                output: OutputId(1),
                projection: CameraProjection::Perspective,
            });
            check_status("perspective", t.status());
            let _ = t.handle_event(&WmEvent::FocusChanged {
                window: Some(WindowId(999)),
            });
            check_status("focus", t.status());
        }
    }
}
