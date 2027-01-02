//! Per-pane content font-size zoom (`Super+= / - / 0`, palette, and `ControlPort`) for
//! terminals, File Viewer, User Guide, and zoomable surfaces, plus notice formatting and
//! persisted override synchronization.

use glyph_wm::{OutputId, SurfaceId, WindowId};

use crate::app::terminals::term_zoom_key;
use crate::app::{StageApp, GUIDE_ZOOM_KEY, VIEWER_ZOOM_KEY};
use crate::providers::terminal::{
    MAX_TERMINAL_CELL_HEIGHT, MIN_TERMINAL_CELL_HEIGHT, TERMINAL_ZOOM_STEP_PX,
};
use crate::providers::HostProvider;
use crate::viewer::VIEWER_ZOOM_STEP_PX;

/// Transient HUD notice color for content font-size zoom feedback.
const ZOOM_NOTICE_COLOR: [f32; 4] = [0.24, 0.78, 0.96, 1.0];
/// Maximum character budget of the dock transient notice pill (`metrics::MAX_TRANSIENT_NOTICE_CHARS`).
const ZOOM_NOTICE_MAX_CHARS: usize = 28;

/// Content zoom operation shared by keyboard bindings, Command Palette, and `ControlPort`.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(in crate::app) enum ZoomAction {
    Get,
    In { repeat: bool },
    Out { repeat: bool },
    Reset,
    Set(f32),
}

/// Kind of content pane resolved by a zoom query or mutation.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(in crate::app) enum ZoomTargetKind {
    Terminal,
    Viewer,
    Guide,
    Other,
}

impl ZoomTargetKind {
    #[must_use]
    pub(in crate::app) const fn as_str(self) -> &'static str {
        match self {
            Self::Terminal => "terminal",
            Self::Viewer => "viewer",
            Self::Guide => "guide",
            Self::Other => "other",
        }
    }
}

/// Structured result of querying or mutating a content pane's font size.
#[derive(Clone, Debug)]
pub(in crate::app) struct ZoomResult {
    pub(in crate::app) kind: ZoomTargetKind,
    pub(in crate::app) target: String,
    pub(in crate::app) window_id: Option<WindowId>,
    pub(in crate::app) font_px: f32,
    pub(in crate::app) default_font_px: f32,
    pub(in crate::app) override_font_px: Option<f32>,
    pub(in crate::app) scale: f32,
    pub(in crate::app) cell_size: Option<(f32, f32)>,
    pub(in crate::app) cols: Option<u16>,
    pub(in crate::app) rows: Option<u16>,
    pub(in crate::app) changed: bool,
}

/// Post-mutation state of a document modal (`FileViewer` or `Guide`) used to persist the override,
/// emit a zoom notice, and build a [`ZoomResult`].
struct DocZoomUpdate {
    kind: ZoomTargetKind,
    key: &'static str,
    display_name: &'static str,
    base_px: f32,
    default_font_px: f32,
    font_px: f32,
    override_font_px: Option<f32>,
    changed: bool,
}

/// Format `(pill_label, full_log_message)` for a terminal zoom notice so the dock pill (capped at
/// 28 chars) always keeps the new pixel size and `(cols×rows)` suffix intact.
pub(in crate::app) fn format_terminal_zoom_notice(
    title: &str,
    px: f32,
    cols: u16,
    rows: u16,
    is_reset: bool,
) -> (String, String) {
    let clean = title.trim();
    let display_name = if clean.is_empty() { "shell" } else { clean };
    let px_i = px.round() as i32;
    let suffix = if is_reset {
        format!(": default ({px_i}px)")
    } else {
        format!(": {px_i}px ({cols}×{rows})")
    };
    let full = if is_reset {
        format!("Terminal {display_name}: default ({px_i}px, {cols}×{rows})")
    } else {
        format!("Terminal {display_name}: {px_i}px ({cols}×{rows})")
    };
    let suffix_chars = suffix.chars().count();
    let budget = ZOOM_NOTICE_MAX_CHARS.saturating_sub(suffix_chars);
    let prefixed = format!("Terminal {display_name}");
    let prefix = if prefixed.chars().count() <= budget {
        prefixed
    } else if display_name.chars().count() <= budget {
        display_name.to_owned()
    } else {
        glyph_ui::truncate_with_ellipsis(display_name, budget.max(1)).into_owned()
    };
    (format!("{prefix}{suffix}"), full)
}

fn format_doc_zoom_notice(name: &str, px: f32, base_px: f32, is_reset: bool) -> (String, String) {
    let px_i = px.round() as i32;
    let scale = (px / base_px.max(1.0)).max(0.1);
    let msg = if is_reset {
        format!("{name}: default ({px_i}px)")
    } else {
        format!("{name}: {px_i}px ({scale:.1}×)")
    };
    (msg.clone(), msg)
}

impl StageApp {
    /// True when content zoom chords (`Super+= / - / 0`) arriving on `output_id` should pass
    /// straight through to a focused nested Wayland, SurfacePort, or remote-stream app rather than
    /// being intercepted by Stage.
    pub(in crate::app) fn should_pass_zoom_to_wayland_on(&self, output_id: OutputId) -> bool {
        if self.zoom_blocked_by_chrome_on(output_id)
            || self.viewer_open_on(output_id)
            || self.guide_open_on(output_id)
            || self.output_in_overview(output_id)
        {
            return false;
        }
        self.wm
            .seat
            .keyboard_focus
            .and_then(|win_id| self.wm.windows.get(&win_id))
            .and_then(|win| self.providers.get(&win.surface))
            .is_some_and(|p| {
                matches!(
                    p,
                    HostProvider::Wayland(_)
                        | HostProvider::ExternalRing(_)
                        | HostProvider::RemoteStream(_)
                )
            })
    }

    /// True when content zoom chords (`Super+= / - / 0`) on the active output should pass
    /// straight through to a focused nested Wayland, SurfacePort, or remote-stream app rather than
    /// being intercepted by Stage.
    pub(in crate::app) fn should_pass_zoom_to_wayland(&self) -> bool {
        match self.active_overlay_output() {
            Some(out) => self.should_pass_zoom_to_wayland_on(out),
            None => {
                if self.zoom_blocked_by_chrome()
                    || self.viewer.is_open()
                    || self.guide.is_open()
                    || self.active_output_in_overview()
                {
                    return false;
                }
                self.wm
                    .seat
                    .keyboard_focus
                    .and_then(|win_id| self.wm.windows.get(&win_id))
                    .and_then(|win| self.providers.get(&win.surface))
                    .is_some_and(|p| {
                        matches!(
                            p,
                            HostProvider::Wayland(_)
                                | HostProvider::ExternalRing(_)
                                | HostProvider::RemoteStream(_)
                        )
                    })
            }
        }
    }

    /// Apply a zoom action on `output_id` to the top-most eligible focused content pane following
    /// strict per-output focus safety:
    /// 1. Any blocking chrome modal open on `output_id` returns `None` (no-op; never scales a
    ///    background pane, while modals on sibling outputs do NOT block `output_id`).
    /// 2. `FileViewer` open on `output_id` -> zooms `FileViewer`.
    /// 3. `Guide` open on `output_id` -> zooms `Guide`.
    /// 4. Overview active on `output_id` -> returns `None` (no-op).
    /// 5. Focused zoomable WM window (e.g. `Terminal`) -> zooms that pane.
    pub(in crate::app) fn dispatch_content_zoom_on(
        &mut self,
        output_id: OutputId,
        action: ZoomAction,
    ) -> Option<ZoomResult> {
        if self.zoom_blocked_by_chrome_on(output_id) {
            return None;
        }
        if self.viewer_open_on(output_id) {
            return Some(self.apply_content_zoom_to_viewer(action, true));
        }
        if self.guide_open_on(output_id) {
            return Some(self.apply_content_zoom_to_guide(action, true));
        }
        if self.output_in_overview(output_id) {
            return None;
        }
        let win_id = self.wm.seat.keyboard_focus?;
        let sid = self.wm.windows.get(&win_id).map(|w| w.surface)?;
        self.apply_content_zoom_to_surface(win_id, sid, action, true)
    }

    /// Apply a zoom action on the active output.
    #[cfg(test)]
    pub(in crate::app) fn dispatch_content_zoom(
        &mut self,
        action: ZoomAction,
    ) -> Option<ZoomResult> {
        if let Some(out) = self.active_overlay_output() {
            return self.dispatch_content_zoom_on(out, action);
        }
        if self.zoom_blocked_by_chrome() {
            return None;
        }
        if self.viewer.is_open() {
            return Some(self.apply_content_zoom_to_viewer(action, true));
        }
        if self.guide.is_open() {
            return Some(self.apply_content_zoom_to_guide(action, true));
        }
        if self.active_output_in_overview() {
            return None;
        }
        let win_id = self.wm.seat.keyboard_focus?;
        let sid = self.wm.windows.get(&win_id).map(|w| w.surface)?;
        self.apply_content_zoom_to_surface(win_id, sid, action, true)
    }

    /// Query or mutate the File Viewer's per-pane content font size.
    pub(in crate::app) fn apply_content_zoom_to_viewer(
        &mut self,
        action: ZoomAction,
        emit_notice: bool,
    ) -> ZoomResult {
        let base_px = self.live_config.theme.font_px;
        let default_font_px = self.viewer.default_font_px(base_px);
        let changed = match action {
            ZoomAction::Get => false,
            ZoomAction::In { .. } => self.viewer.step_font_size(VIEWER_ZOOM_STEP_PX, base_px).0,
            ZoomAction::Out { .. } => self.viewer.step_font_size(-VIEWER_ZOOM_STEP_PX, base_px).0,
            ZoomAction::Reset => self.viewer.reset_font_size(base_px).0,
            ZoomAction::Set(px) => self.viewer.set_font_px_override(Some(px), base_px),
        };
        let update = DocZoomUpdate {
            kind: ZoomTargetKind::Viewer,
            key: VIEWER_ZOOM_KEY,
            display_name: "File Viewer",
            base_px,
            default_font_px,
            font_px: self.viewer.effective_font_px(base_px),
            override_font_px: self.viewer.font_px_override(),
            changed,
        };
        self.finish_doc_zoom(action, emit_notice, update)
    }

    /// Query or mutate the User Guide's per-pane content font size.
    pub(in crate::app) fn apply_content_zoom_to_guide(
        &mut self,
        action: ZoomAction,
        emit_notice: bool,
    ) -> ZoomResult {
        let base_px = self.live_config.theme.font_px;
        let default_font_px = self.guide.default_font_px(base_px);
        let changed = match action {
            ZoomAction::Get => false,
            ZoomAction::In { .. } => self.guide.step_font_size(VIEWER_ZOOM_STEP_PX, base_px).0,
            ZoomAction::Out { .. } => self.guide.step_font_size(-VIEWER_ZOOM_STEP_PX, base_px).0,
            ZoomAction::Reset => self.guide.reset_font_size(base_px).0,
            ZoomAction::Set(px) => self.guide.set_font_px_override(Some(px), base_px),
        };
        let update = DocZoomUpdate {
            kind: ZoomTargetKind::Guide,
            key: GUIDE_ZOOM_KEY,
            display_name: "Guide",
            base_px,
            default_font_px,
            font_px: self.guide.effective_font_px(base_px),
            override_font_px: self.guide.font_px_override(),
            changed,
        };
        self.finish_doc_zoom(action, emit_notice, update)
    }

    fn finish_doc_zoom(
        &mut self,
        action: ZoomAction,
        emit_notice: bool,
        update: DocZoomUpdate,
    ) -> ZoomResult {
        let map_changed = match update.override_font_px {
            Some(ov) => self
                .pane_font_sizes
                .insert(update.key.to_owned(), ov)
                .is_none_or(|prev| (prev - ov).abs() > 1e-3),
            None => self.pane_font_sizes.remove(update.key).is_some(),
        };
        if !matches!(action, ZoomAction::Get) {
            if map_changed {
                self.mark_state_dirty();
            }
            if update.changed || map_changed {
                self.screens.mark_redraw_all();
            }
            if emit_notice {
                let (pill, msg) = format_doc_zoom_notice(
                    update.display_name,
                    update.font_px,
                    update.base_px,
                    matches!(action, ZoomAction::Reset) || update.override_font_px.is_none(),
                );
                self.record_diagnostic_notice("info", "zoom", pill, msg, ZOOM_NOTICE_COLOR);
            }
        }
        ZoomResult {
            kind: update.kind,
            target: update.key.to_owned(),
            window_id: None,
            font_px: update.font_px,
            default_font_px: update.default_font_px,
            override_font_px: update.override_font_px,
            scale: update.font_px / update.base_px.max(1.0),
            cell_size: None,
            cols: None,
            rows: None,
            changed: update.changed || map_changed,
        }
    }

    /// Query or mutate one WM surface's content font size (terminals and any future zoomable
    /// `HostProvider`). Returns `None` for non-zoomable surfaces (e.g. Wayland, 3D Repo).
    pub(in crate::app) fn apply_content_zoom_to_surface(
        &mut self,
        win_id: WindowId,
        sid: SurfaceId,
        action: ZoomAction,
        emit_notice: bool,
    ) -> Option<ZoomResult> {
        let font_aspect = self.compositor_font_aspect();
        let title = self
            .wm
            .windows
            .get(&win_id)
            .map(|w| w.title.clone())
            .unwrap_or_default();

        let is_floating = self.wm.is_floating_window(win_id);
        match self.providers.get_mut(&sid)? {
            HostProvider::Terminal(term) => {
                let zoom_key = term_zoom_key(term.target(), term.id());
                let default_font_px = self
                    .live_config
                    .terminal
                    .cell_height
                    .clamp(MIN_TERMINAL_CELL_HEIGHT, MAX_TERMINAL_CELL_HEIGHT)
                    .round();
                // For floating terminals, defer `send_size` synchronously across
                // `wm.set_window_constraints` so outer bounds re-clamp to the new `(step_x, step_y)`
                // before 1 exact resize is sent (zero timers, zero double resize).
                let send_immediately = !is_floating;
                if send_immediately {
                    term.set_font_aspect(font_aspect);
                } else {
                    let _ = term.set_font_aspect_deferred_resize(font_aspect);
                }
                let changed = match action {
                    ZoomAction::Get => false,
                    ZoomAction::In { .. } => {
                        term.step_font_size_detailed(TERMINAL_ZOOM_STEP_PX, send_immediately)
                            .0
                    }
                    ZoomAction::Out { .. } => {
                        term.step_font_size_detailed(-TERMINAL_ZOOM_STEP_PX, send_immediately)
                            .0
                    }
                    ZoomAction::Reset => term.reset_font_size_detailed(send_immediately).0,
                    ZoomAction::Set(px) => {
                        term.set_font_size_override_inner(Some(px), send_immediately)
                    }
                };
                let font_px = term.effective_font_px();
                let override_font_px = term.font_size_override();
                let cell_size = term.cell_size();
                let (mut cols, mut rows) = term.desired_cells();
                let fresh_constraints =
                    glyph_port::SurfaceProvider::meta(term.as_ref()).constraints;
                let fallback_name = term.id().to_owned();

                let constraints_changed = self
                    .wm
                    .windows
                    .get(&win_id)
                    .is_some_and(|w| w.constraints != fresh_constraints);
                if constraints_changed {
                    self.wm.set_window_constraints(win_id, fresh_constraints);
                }
                if !matches!(action, ZoomAction::Get) && is_floating {
                    if constraints_changed {
                        self.drain_wm_effects();
                    }
                    if let Some(HostProvider::Terminal(term)) = self.providers.get_mut(&sid) {
                        term.flush_deferred_config_resize();
                        (cols, rows) = term.desired_cells();
                    }
                }

                let map_changed = match override_font_px {
                    Some(ov) => self
                        .pane_font_sizes
                        .insert(zoom_key.clone(), ov)
                        .is_none_or(|prev| (prev - ov).abs() > 1e-3),
                    None => self.pane_font_sizes.remove(&zoom_key).is_some(),
                };

                if !matches!(action, ZoomAction::Get) {
                    if changed {
                        self.clear_hovered_terminal_link();
                        self.refresh_hovered_terminal_link_from_cursor();
                    }
                    if map_changed {
                        self.mark_state_dirty();
                    }
                    if emit_notice {
                        let name = if title.trim().is_empty() {
                            fallback_name.as_str()
                        } else {
                            title.as_str()
                        };
                        let (pill, msg) = format_terminal_zoom_notice(
                            name,
                            font_px,
                            cols,
                            rows,
                            matches!(action, ZoomAction::Reset) || override_font_px.is_none(),
                        );
                        self.record_diagnostic_notice("info", "zoom", pill, msg, ZOOM_NOTICE_COLOR);
                    }
                    if changed || constraints_changed || map_changed || emit_notice {
                        self.screens.mark_redraw_all();
                    }
                }

                Some(ZoomResult {
                    kind: ZoomTargetKind::Terminal,
                    target: zoom_key,
                    window_id: Some(win_id),
                    font_px,
                    default_font_px,
                    override_font_px,
                    scale: font_px / default_font_px.max(1.0),
                    cell_size: Some(cell_size),
                    cols: Some(cols),
                    rows: Some(rows),
                    changed: changed || map_changed,
                })
            }
            other => {
                let current_px = other.font_px()?;
                let changed = match action {
                    ZoomAction::Get => false,
                    ZoomAction::In { .. } => {
                        other.set_font_px_override(Some(current_px + VIEWER_ZOOM_STEP_PX))
                    }
                    ZoomAction::Out { .. } => {
                        other.set_font_px_override(Some(current_px - VIEWER_ZOOM_STEP_PX))
                    }
                    ZoomAction::Reset => other.set_font_px_override(None),
                    ZoomAction::Set(px) => other.set_font_px_override(Some(px)),
                };
                let font_px = other.font_px().unwrap_or(current_px);
                let override_font_px = other.font_px_override();
                let cell_size = other.cell_size();
                if !matches!(action, ZoomAction::Get) && changed {
                    self.screens.mark_redraw_all();
                }
                Some(ZoomResult {
                    kind: ZoomTargetKind::Other,
                    target: format!("window:{}", win_id.0),
                    window_id: Some(win_id),
                    font_px,
                    default_font_px: font_px,
                    override_font_px,
                    scale: 1.0,
                    cell_size,
                    cols: None,
                    rows: None,
                    changed,
                })
            }
        }
    }
}
