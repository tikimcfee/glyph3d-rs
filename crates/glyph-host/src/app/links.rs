//! StageApp clickable-link hover, underline overlay, `Ctrl`/`Cmd+Click` activation, remote OAuth
//! loopback handling, and floating File Viewer outcome dispatch.

use std::path::{Path, PathBuf};
use std::sync::Arc;

use glam::Vec2;
use glyph_ui::links::{
    decode_viewer_text_bounded, detect_oauth_loopback, document_title, format_byte_size,
    is_same_host, resolve_file_ref, LinkKind, ResolvedFilePath,
};
use glyph_wm::{OutputId, SurfaceId, WindowId};
use term_cells::{attrs, Screen};
use winit::window::CursorIcon;

use super::{output, StageApp};
use crate::guide::GuideOutcome;
use crate::input::{resolve_hit, HoverOwner};
use crate::links::{
    detect_document_mode, local_machine_hostname, LinkOrigin, LoadedViewerFile,
    ResolvedTerminalLink, MAX_VIEWER_FILE_BYTES,
};
use crate::metrics::NOTICE_ACTION_WARN_COLOR;
use crate::providers::terminal::TerminalProvider;
use crate::providers::HostProvider;
use crate::viewer::{LargeRemoteConfirm, ViewerOutcome};

const NOTICE_INFO_COLOR: [f32; 4] = [0.38, 0.72, 0.98, 1.0];

/// In-flight non-blocking `OP_READ_FILE` fetch awaiting its bus reply.
#[derive(Clone, Debug)]
pub(super) struct PendingRemoteFile {
    pub(super) output_id: Option<OutputId>,
    pub(super) host: String,
    pub(super) path: String,
    pub(super) line: Option<u32>,
    pub(super) push_viewer_history: bool,
    pub(super) max_bytes: u64,
}

/// Active hovered link inside a terminal window while `Ctrl` or `Cmd`/`Super` is held.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct HoveredTerminalLink {
    pub(super) output_id: OutputId,
    pub(super) window_id: WindowId,
    pub(super) surface_id: SurfaceId,
    pub(super) link: ResolvedTerminalLink,
}

/// Cached hovered-link underlined screen keyed by `(screen_id, screen_gen, hover_gen, config_gen)`.
pub(super) struct CachedHoveredLinkScreen {
    screen_id: u64,
    screen_gen: u64,
    hover_gen: u64,
    config_gen: u64,
    screen: Arc<Screen>,
}

pub(super) fn rgba_f32_to_u32(rgba: [f32; 4]) -> u32 {
    let ch = |v: f32| -> u8 { (v.clamp(0.0, 1.0) * 255.0).round() as u8 };
    term_cells::rgba(ch(rgba[0]), ch(rgba[1]), ch(rgba[2]), ch(rgba[3]))
}

fn apply_link_underlines_to_screen(
    screen: &Arc<Screen>,
    link: &ResolvedTerminalLink,
    accent_rgba: [f32; 4],
    hover_gen: u64,
) -> Arc<Screen> {
    if link.cell_spans.is_empty() {
        return Arc::clone(screen);
    }
    let mut cloned = (**screen).clone();
    let ul_color = rgba_f32_to_u32(accent_rgba);
    let tagged_gen =
        (1u64 << 63) | (cloned.generation.wrapping_mul(0x9E37_79B9_7F4A_7C15) ^ hover_gen.max(1));
    cloned.generation = tagged_gen;
    if cloned.row_gen.len() != usize::from(cloned.rows) {
        cloned
            .row_gen
            .resize(usize::from(cloned.rows), screen.generation);
    }
    for span in &link.cell_spans {
        if span.row >= cloned.rows {
            continue;
        }
        let cols = usize::from(cloned.cols);
        let row_start = usize::from(span.row) * cols;
        let start = span.col_start.min(cloned.cols) as usize;
        let end = span.col_end.min(cloned.cols) as usize;
        for col in start..end {
            let cell = cloned.cells[row_start + col];
            if cell.width == 0 {
                continue;
            }
            let mut entry = cloned.style(cell.style);
            entry.attrs = (entry.attrs & !attrs::UNDERLINE_MASK)
                | (attrs::UNDERLINE_SINGLE << attrs::UNDERLINE_SHIFT)
                | attrs::UNDERLINE_COLOR;
            entry.ul = ul_color;
            if let Some(new_style) = cloned.try_push_style(entry) {
                cloned.cells[row_start + col].style = new_style;
            }
        }
        if let Some(rg) = cloned.row_gen.get_mut(usize::from(span.row)) {
            *rg = tagged_gen;
        }
    }
    Arc::new(cloned)
}

impl StageApp {
    /// Whether the link hover/click modifier (`Ctrl` or `Cmd`/`Super`, without `Alt` or `Shift`)
    /// is held. Requiring `!m.shift` ensures `Shift+Ctrl/Cmd+Click` extends or bypasses selection
    /// cleanly instead of accidentally opening links.
    #[must_use]
    pub(super) fn link_modifier_held(&self) -> bool {
        let m = self.modifiers.modifiers();
        (m.ctrl || m.super_key) && !m.alt && !m.shift
    }

    /// Look up the fallback directory from `TermInfo.cwd` for `term` when live OSC 7 `pwd()` is
    /// unavailable.
    pub(super) fn terminal_fallback_cwd(&self, term: &TerminalProvider) -> Option<&str> {
        self.terms
            .terminals_of(term.target())
            .iter()
            .find(|info| info.id == term.id())
            .map(|info| info.cwd.trim())
            .filter(|dir| !dir.is_empty())
    }

    pub(super) fn local_host_name(&self) -> Option<String> {
        self.fleet
            .local_host()
            .filter(|h| !h.trim().is_empty())
            .or_else(|| local_machine_hostname().map(str::to_owned))
    }

    pub(super) fn is_this_machine_host(&self, host: &str) -> bool {
        if let Some(fleet_host) = self.fleet.local_host() {
            if is_same_host(host, &fleet_host) {
                return true;
            }
        }
        if let Some(os_host) = local_machine_hostname() {
            if is_same_host(host, os_host) {
                return true;
            }
        }
        is_same_host(host, "")
    }

    /// Resolve a clickable link inside whichever terminal surface lies under output-local `pt`.
    pub(super) fn terminal_link_at_output_pt(
        &self,
        output_id: OutputId,
        pt: Vec2,
    ) -> Option<(WindowId, SurfaceId, ResolvedTerminalLink)> {
        let (viewport, camera) = self
            .screens
            .get(output_id)
            .map(|s| (s.logical_size, s.camera))?;
        let popups = self.active_popup_hit_regions(output_id);
        let hud = output::hit_regions(&self.outputs, output_id);
        let (owner, _, local_opt) = resolve_hit(
            output_id,
            pt,
            viewport,
            &camera,
            &self.wm,
            hud,
            &popups,
            self.live_config.theme.titlebar_height,
        );
        let (Some(HoverOwner::WindowSurface(win_id, sid)), Some(local)) = (owner, local_opt) else {
            return None;
        };
        let Some(HostProvider::Terminal(term)) = self.providers.get(&sid) else {
            return None;
        };
        let fallback_cwd = self.terminal_fallback_cwd(term);
        let local_host = self.local_host_name();
        let link = term.link_at_px(local.x, local.y, fallback_cwd, local_host.as_deref())?;
        Some((win_id, sid, link))
    }

    /// Clear any active hovered terminal link underline and dock preview.
    pub(super) fn clear_hovered_terminal_link(&mut self) -> bool {
        if self.hovered_link.take().is_some() {
            self.hovered_link_gen = self.hovered_link_gen.wrapping_add(1);
            self.hovered_link_screen = None;
            self.screens.mark_redraw_all();
            true
        } else {
            false
        }
    }

    /// Update hovered terminal link state from pointer position `pt` on `output_id`.
    /// Returns `true` when an underlined terminal link is currently active under the pointer.
    pub(super) fn update_hovered_terminal_link(&mut self, output_id: OutputId, pt: Vec2) -> bool {
        let blocked = !self.link_modifier_held()
            || self.palette_open_on(output_id)
            || self.viewer_open_on(output_id)
            || self.guide_open_on(output_id)
            || self.settings_open_on(output_id)
            || self.spawn_modal_open_on(output_id)
            || self.drag.is_active()
            || self
                .dock_for(output_id)
                .is_some_and(crate::dock::DockController::is_pointer_active)
            || self.alt_orbit_drag.is_some();
        if blocked {
            self.clear_hovered_terminal_link();
            return false;
        }
        let next =
            self.terminal_link_at_output_pt(output_id, pt)
                .map(|(window_id, surface_id, link)| HoveredTerminalLink {
                    output_id,
                    window_id,
                    surface_id,
                    link,
                });
        let active = next.is_some();
        if self.hovered_link != next {
            self.hovered_link = next;
            self.hovered_link_gen = self.hovered_link_gen.wrapping_add(1);
            self.hovered_link_screen = None;
            self.screens.mark_redraw_all();
        }
        active
    }

    /// Re-evaluate hovered terminal link state at the last known pointer position (for live
    /// `Ctrl`/`Cmd` press and release without moving the mouse).
    pub(super) fn refresh_hovered_terminal_link_from_cursor(&mut self) {
        let prev_output = self.hovered_link.as_ref().map(|h| h.output_id);
        let Some(output_id) = self.pointer_output else {
            self.clear_hovered_terminal_link();
            return;
        };
        let Some(win_id) = self.screens.get(output_id).map(|s| s.window.id()) else {
            self.clear_hovered_terminal_link();
            return;
        };
        let Some(pt) = self.cursor_pos.get(&win_id).copied() else {
            self.clear_hovered_terminal_link();
            return;
        };
        let was_active = self.hovered_link.is_some();
        let active = self.update_hovered_terminal_link(output_id, pt);
        let hovered_terminal_icon = match self.pointer_router.hovered() {
            Some(HoverOwner::WindowSurface(_, sid)) => match self.providers.get(&sid) {
                Some(HostProvider::Terminal(term)) => {
                    Some(if term.wants_text_cursor(self.modifiers.modifiers()) {
                        CursorIcon::Text
                    } else {
                        CursorIcon::Default
                    })
                }
                _ => None,
            },
            _ => None,
        };
        if active {
            self.set_output_cursor(output_id, CursorIcon::Pointer);
        } else if let Some(icon) = hovered_terminal_icon {
            if was_active {
                if let Some(out) = prev_output.filter(|&o| o != output_id) {
                    self.set_output_cursor(out, CursorIcon::Default);
                }
            }
            self.set_output_cursor(output_id, icon);
        } else if was_active {
            if let Some(out) = prev_output {
                self.set_output_cursor(out, CursorIcon::Default);
            }
            self.set_output_cursor(output_id, CursorIcon::Default);
        }
    }

    /// Return `screen` with the active hovered link underlined in the theme accent color when
    /// `(win_id, sid)` matches `self.hovered_link`, or clone the `Arc` cheaply otherwise.
    /// Caches the underlined `Arc<Screen>` by `(screen_id, generation, hovered_link_gen, config_gen)`
    /// so frames while hovering a link avoid re-cloning the full terminal cell grid while updating
    /// immediately on live theme accent reloads.
    pub(super) fn screen_with_hovered_link(
        &mut self,
        win_id: WindowId,
        sid: SurfaceId,
        screen: &Arc<Screen>,
    ) -> Arc<Screen> {
        let Some(hovered) = self.hovered_link.as_ref() else {
            return Arc::clone(screen);
        };
        if hovered.window_id != win_id || hovered.surface_id != sid {
            return Arc::clone(screen);
        }
        let screen_id = screen.screen_id;
        let screen_gen = screen.generation;
        let hover_gen = self.hovered_link_gen;
        let config_gen = self.config_gen;
        if let Some(cached) = self.hovered_link_screen.as_ref() {
            if cached.screen_id == screen_id
                && cached.screen_gen == screen_gen
                && cached.hover_gen == hover_gen
                && cached.config_gen == config_gen
            {
                return Arc::clone(&cached.screen);
            }
        }
        let style_tag = hover_gen.max(1) ^ config_gen.wrapping_mul(0x517C_C1B7_2722_0A95);
        let underlined = apply_link_underlines_to_screen(
            screen,
            &hovered.link,
            self.live_config.theme.accent.0,
            style_tag,
        );
        self.hovered_link_screen = Some(CachedHoveredLinkScreen {
            screen_id,
            screen_gen,
            hover_gen,
            config_gen,
            screen: Arc::clone(&underlined),
        });
        underlined
    }

    /// Handle a `Ctrl`/`Cmd+Left-Click` on a terminal link, bypassing `MouseTracking` TUIs.
    pub(super) fn terminal_link_click(&mut self, output_id: OutputId, pt: Vec2) -> bool {
        if !self.link_modifier_held() {
            return false;
        }
        let Some((win_id, _sid, link)) = self.terminal_link_at_output_pt(output_id, pt) else {
            return false;
        };
        self.dismiss_grabbing_popups_except(None);
        self.leave_hover();
        self.link_click_captured = true;
        self.wm.dispatch(glyph_wm::WmAction::FocusWindow(win_id));
        self.drain_wm_effects();
        self.activate_link(
            Some(output_id),
            link.kind,
            &link.raw,
            link.resolved_file,
            link.origin,
            None,
            false,
        );
        self.screens.mark_redraw_all();
        true
    }

    /// Dispatch a clicked hyperlink or file reference from a terminal, User Guide, or File Viewer.
    #[expect(
        clippy::too_many_arguments,
        reason = "link activation forwards output anchor, link metadata, origin, base_dir, and viewer history flag"
    )]
    pub(super) fn activate_link(
        &mut self,
        output_id: Option<OutputId>,
        kind: LinkKind,
        raw: &str,
        resolved_file: Option<ResolvedFilePath>,
        origin: LinkOrigin,
        base_dir: Option<&Path>,
        push_viewer_history: bool,
    ) {
        match kind {
            LinkKind::WebUrl(url) => self.activate_web_url(&url, &origin),
            LinkKind::Mailto(addr) => {
                if let Err(err) = (self.url_opener)(&addr) {
                    self.record_diagnostic_error("links", "LINK ERR", err);
                }
            }
            LinkKind::FileRef(target) => {
                let resolved = resolved_file.unwrap_or_else(|| {
                    resolve_file_ref(&target, base_dir.and_then(|p| p.to_str()))
                });
                self.activate_file_ref(
                    output_id,
                    &resolved,
                    &origin,
                    base_dir,
                    push_viewer_history,
                    raw,
                );
            }
        }
    }

    fn activate_web_url(&mut self, url: &str, origin: &LinkOrigin) {
        if let LinkOrigin::Remote { host } = origin {
            if let Some(auth) = detect_oauth_loopback(url) {
                if self.live_config.links.remote_oauth_ssh_forward {
                    match self
                        .loopback_bridge
                        .ensure_forward(host, &auth.host, auth.port)
                    {
                        Ok(handle) => {
                            let state = if handle.reused { "reused" } else { "started" };
                            let pid_note = handle
                                .pid
                                .map_or_else(String::new, |pid| format!(" (pid {pid})"));
                            self.record_diagnostic_notice(
                                "info",
                                "links",
                                format!("OAUTH FWD {host}:{}", auth.port),
                                format!(
                                    "Loopback forward {state} for {host} 127.0.0.1:{}{pid_note}",
                                    auth.port
                                ),
                                self.live_config.theme.accent.0,
                            );
                        }
                        Err(err) => {
                            self.record_diagnostic_error(
                                "links",
                                format!("OAUTH ERR {host}:{}", auth.port),
                                err,
                            );
                        }
                    }
                    if let Err(err) = (self.url_opener)(url) {
                        self.record_diagnostic_error("links", "LINK ERR", err);
                    }
                    return;
                }
                if let Err(err) = (self.url_opener)(url) {
                    self.record_diagnostic_error("links", "LINK ERR", err);
                    return;
                }
                self.record_diagnostic_notice(
                    "warn",
                    "links",
                    format!("OAUTH {host}:{}", auth.port),
                    format!(
                        "Opened remote OAuth URL for {host} (callback 127.0.0.1:{}); forward port {} or enable links.remote_oauth_ssh_forward in Settings -> Behavior",
                        auth.port, auth.port
                    ),
                    NOTICE_ACTION_WARN_COLOR,
                );
                return;
            }
        }
        if let Err(err) = (self.url_opener)(url) {
            self.record_diagnostic_error("links", "LINK ERR", err);
        }
    }

    fn activate_file_ref(
        &mut self,
        output_id: Option<OutputId>,
        resolved: &ResolvedFilePath,
        origin: &LinkOrigin,
        base_dir: Option<&Path>,
        push_viewer_history: bool,
        raw: &str,
    ) {
        let anchor_output = output_id.or_else(|| self.active_control_output());
        let remote_host = match origin {
            LinkOrigin::Remote { host } => Some(host.as_str()),
            LinkOrigin::Local => resolved
                .host
                .as_deref()
                .filter(|h| !self.is_this_machine_host(h)),
        };
        if let Some(host) = remote_host {
            if let Some(fetcher) = self.remote_file_fetcher.as_ref() {
                match fetcher.fetch_file(host, &resolved.path, MAX_VIEWER_FILE_BYTES) {
                    Ok(bytes) => {
                        if bytes.len() as u64 > MAX_VIEWER_FILE_BYTES {
                            self.record_diagnostic_error(
                                "viewer",
                                "VIEW ERR",
                                format!("{host}:{} exceeds 2 MiB viewer limit", resolved.path),
                            );
                            return;
                        }
                        if bytes.contains(&0) {
                            self.record_diagnostic_error(
                                "viewer",
                                "VIEW ERR",
                                format!("{host}:{} is binary", resolved.path),
                            );
                            return;
                        }
                        let Ok(text) = String::from_utf8(bytes) else {
                            self.record_diagnostic_error(
                                "viewer",
                                "VIEW ERR",
                                format!("{host}:{} is not valid UTF-8", resolved.path),
                            );
                            return;
                        };
                        let path = PathBuf::from(&resolved.path);
                        let title = path
                            .file_name()
                            .and_then(|n| n.to_str())
                            .filter(|s| !s.is_empty())
                            .unwrap_or("File")
                            .to_owned();
                        let loaded = LoadedViewerFile {
                            mode: detect_document_mode(&path),
                            subtitle: resolved.path.clone(),
                            path,
                            title,
                            text,
                        };
                        self.prepare_viewer_open(anchor_output);
                        self.viewer.open_loaded(
                            loaded,
                            LinkOrigin::Remote {
                                host: host.to_owned(),
                            },
                            resolved.line,
                            push_viewer_history,
                        );
                        self.screens.mark_redraw_all();
                        return;
                    }
                    Err(err) => {
                        self.record_diagnostic_error("viewer", "REMOTE FILE ERR", err);
                        return;
                    }
                }
            }
            if let Some(ticket) = self
                .fleet
                .read_file(host, &resolved.path, MAX_VIEWER_FILE_BYTES)
            {
                self.pending_remote_files.insert(
                    ticket,
                    PendingRemoteFile {
                        output_id: anchor_output,
                        host: host.to_owned(),
                        path: resolved.path.clone(),
                        line: resolved.line,
                        push_viewer_history,
                        max_bytes: MAX_VIEWER_FILE_BYTES,
                    },
                );
                self.record_diagnostic_notice(
                    "info",
                    "viewer",
                    format!("LOADING {host}: {}", short_basename(&resolved.path)),
                    format!("Reading remote file {host}:{}", resolved.path),
                    NOTICE_INFO_COLOR,
                );
                return;
            }
            self.record_diagnostic_notice(
                "info",
                "links",
                format!("REMOTE {host}: {}", short_basename(&resolved.path)),
                format!(
                    "Remote file on {host}: {} (raw: {raw}); fleet bus is offline",
                    resolved.path
                ),
                NOTICE_ACTION_WARN_COLOR,
            );
            return;
        }

        let local_path = resolve_local_candidate_path(&resolved.path, base_dir);
        match self
            .viewer
            .open_local_file(&local_path, resolved.line, push_viewer_history)
        {
            Ok(_) => {
                self.prepare_viewer_open(anchor_output);
                self.screens.mark_redraw_all();
            }
            Err(err) => {
                self.record_diagnostic_error("viewer", "VIEW ERR", err);
            }
        }
    }

    pub(super) fn prepare_viewer_open(&mut self, output_id: Option<OutputId>) {
        self.clear_hovered_terminal_link();
        if self.palette.is_open() {
            self.close_palette();
        }
        let _ = self.settings.yield_to_overlay();
        let _ = self.guide.on_blur();
        let resolved = output_id
            .filter(|id| self.wm.outputs.contains_key(id))
            .or_else(|| self.active_control_output());
        self.modal_outputs.viewer = resolved;
        self.sync_capture_state();
    }

    pub(super) fn apply_viewer_outcome(&mut self, output_id: OutputId, outcome: ViewerOutcome) {
        self.apply_viewer_outcome_opt(Some(output_id), outcome);
    }

    pub(super) fn apply_viewer_outcome_opt(
        &mut self,
        output_id: Option<OutputId>,
        outcome: ViewerOutcome,
    ) {
        match outcome {
            ViewerOutcome::Ignored => {}
            ViewerOutcome::Redraw => {
                self.screens.mark_redraw_all();
            }
            ViewerOutcome::Closed => {
                self.modal_outputs.viewer = None;
                self.sync_capture_state();
                self.screens.mark_redraw_all();
            }
            ViewerOutcome::OpenLink {
                target,
                raw,
                base_dir,
                origin,
            } => {
                let anchor = output_id.or_else(|| self.viewer_owner());
                self.activate_link(
                    anchor,
                    target,
                    &raw,
                    None,
                    origin,
                    base_dir.as_deref(),
                    true,
                );
                self.screens.mark_redraw_all();
            }
            ViewerOutcome::ConfirmLargeRemote(confirm) => {
                if let Some(ticket) =
                    self.fleet
                        .read_file(&confirm.host, &confirm.path, confirm.size)
                {
                    let label = short_basename(&confirm.path).to_owned();
                    let host = confirm.host.clone();
                    let path = confirm.path.clone();
                    let size = confirm.size;
                    let anchor = output_id
                        .or_else(|| self.viewer_owner())
                        .or_else(|| self.active_control_output());
                    self.pending_remote_files.insert(
                        ticket,
                        PendingRemoteFile {
                            output_id: anchor,
                            host: confirm.host,
                            path: confirm.path,
                            line: confirm.line,
                            push_viewer_history: false,
                            max_bytes: size,
                        },
                    );
                    self.record_diagnostic_notice(
                        "info",
                        "viewer",
                        format!("LOADING {host}: {label} ({})", format_byte_size(size)),
                        format!("Reading full remote file {host}:{path}"),
                        NOTICE_INFO_COLOR,
                    );
                } else {
                    self.record_diagnostic_error(
                        "viewer",
                        "REMOTE FILE ERR",
                        format!("Fleet bus is offline for {}:{}", confirm.host, confirm.path),
                    );
                }
                self.screens.mark_redraw_all();
            }
        }
    }

    /// Drain pending fleet bus RPC replies (`OP_READ_FILE`, `OP_SPAWN`, and `OP_SEND`).
    pub(super) fn drain_fleet_replies(&mut self) {
        let replies = self.fleet.take_replies();
        if replies.is_empty() {
            return;
        }
        for reply in replies {
            if let Some(pending_spawn) = self.pending_agent_spawns.remove(&reply.ticket) {
                self.handle_agent_spawn_reply(pending_spawn, &reply);
                continue;
            }
            if let Some((chat_sid, sent_text)) = self.pending_chat_sends.remove(&reply.ticket) {
                if let Some(HostProvider::AgentChat(chat)) = self.providers.get_mut(&chat_sid) {
                    match &reply.result {
                        Ok(_) => chat.set_send_error(None),
                        Err(err) => chat.restore_failed_send(err.clone(), &sent_text),
                    }
                    let _ = self.mark_surface_output_if_shown(chat_sid);
                }
                continue;
            }
            let Some(pending) = self.pending_remote_files.remove(&reply.ticket) else {
                continue;
            };
            let target_output = pending
                .output_id
                .filter(|id| self.wm.outputs.contains_key(id))
                .or_else(|| self.active_control_output());
            match fleet_client::decode_read_file_reply(&reply) {
                Ok(fleet_client::ReadFileOutcome::Loaded { path, bytes }) => {
                    let resolved_path = if path.is_empty() { pending.path } else { path };
                    let pb = PathBuf::from(&resolved_path);
                    match decode_viewer_text_bounded(&pb, bytes, pending.max_bytes) {
                        Ok(text) => {
                            let mode = detect_document_mode(&pb);
                            let title = document_title(&pb, mode, &text);
                            let loaded = LoadedViewerFile {
                                mode,
                                subtitle: resolved_path,
                                path: pb,
                                title,
                                text,
                            };
                            self.diagnostics.clear_notice();
                            self.prepare_viewer_open(target_output);
                            self.viewer.open_loaded(
                                loaded,
                                LinkOrigin::Remote { host: pending.host },
                                pending.line,
                                pending.push_viewer_history,
                            );
                            self.screens.mark_redraw_all();
                        }
                        Err(err) => {
                            self.record_diagnostic_error(
                                "viewer",
                                "VIEW ERR",
                                format!("{}:{err}", pending.host),
                            );
                        }
                    }
                }
                Ok(fleet_client::ReadFileOutcome::TooLarge {
                    path,
                    size,
                    max_bytes,
                    ceiling_bytes,
                }) => {
                    let resolved_path = if path.is_empty() { pending.path } else { path };
                    if size <= ceiling_bytes {
                        self.diagnostics.clear_notice();
                        self.prepare_viewer_open(target_output);
                        self.viewer.open_large_remote_confirm(
                            LargeRemoteConfirm {
                                host: pending.host,
                                path: resolved_path,
                                line: pending.line,
                                size,
                                push_history: pending.push_viewer_history,
                            },
                            max_bytes,
                            ceiling_bytes,
                        );
                        self.screens.mark_redraw_all();
                    } else {
                        self.record_diagnostic_error(
                            "viewer",
                            "VIEW ERR",
                            format!(
                                "{}:{} is {} (exceeds {} remote read limit)",
                                pending.host,
                                resolved_path,
                                format_byte_size(size),
                                format_byte_size(ceiling_bytes)
                            ),
                        );
                    }
                }
                Err(err) => {
                    self.record_diagnostic_error(
                        "viewer",
                        "REMOTE FILE ERR",
                        format!("{}:{}: {err}", pending.host, pending.path),
                    );
                }
            }
        }
    }

    pub(super) fn apply_guide_outcome(&mut self, output_id: OutputId, outcome: GuideOutcome) {
        self.apply_guide_outcome_opt(Some(output_id), outcome);
    }

    pub(super) fn apply_guide_outcome_opt(
        &mut self,
        output_id: Option<OutputId>,
        outcome: GuideOutcome,
    ) {
        match outcome {
            GuideOutcome::Ignored => {}
            GuideOutcome::Redraw => {
                self.screens.mark_redraw_all();
            }
            GuideOutcome::Closed => {
                self.modal_outputs.guide = None;
                self.sync_capture_state();
                self.screens.mark_redraw_all();
            }
            GuideOutcome::OpenLink { target, raw } => {
                let base_dir = default_guide_base_dir();
                let anchor = output_id.or_else(|| self.guide_owner());
                self.activate_link(
                    anchor,
                    target,
                    &raw,
                    None,
                    LinkOrigin::Local,
                    base_dir.as_deref(),
                    false,
                );
                self.screens.mark_redraw_all();
            }
        }
    }
}

fn short_basename(path: &str) -> &str {
    path.rsplit('/').find(|s| !s.is_empty()).unwrap_or(path)
}

fn default_guide_base_dir() -> Option<PathBuf> {
    if let Ok(cwd) = std::env::current_dir() {
        if cwd.join("docs/stage-guide.md").is_file() {
            return Some(cwd);
        }
    }
    if let Some(checkout) = glyph_text::checkout_root() {
        if checkout.join("docs/stage-guide.md").is_file() {
            return Some(checkout);
        }
    }
    std::env::current_dir().ok()
}

fn resolve_local_candidate_path(path: &str, base_dir: Option<&Path>) -> PathBuf {
    let p = Path::new(path);
    if p.is_absolute() || path.starts_with("~/") || path == "~" {
        return PathBuf::from(path);
    }
    if let Some(base) = base_dir {
        let joined = base.join(p);
        if joined.exists() {
            return joined;
        }
        // If `base_dir` was `docs/` and the link was `docs/stage.md`, try its parent too.
        if let Some(parent) = base.parent() {
            let parent_joined = parent.join(p);
            if parent_joined.exists() {
                return parent_joined;
            }
        }
        return joined;
    }
    if let Ok(cwd) = std::env::current_dir() {
        let joined = cwd.join(p);
        if joined.exists() {
            return joined;
        }
    }
    PathBuf::from(path)
}

#[cfg(test)]
mod tests {
    use super::*;
    use glyph_ui::links::FileRefTarget;
    use term_cells::LogicalCellSpan;

    #[test]
    fn apply_link_underlines_to_screen_stamps_only_target_spans_and_bumps_row_gen() {
        let mut screen = Screen::new(20, 3);
        screen.generation = 7;
        let white_style = screen.push_resolved_style(0xFFFF_FFFF, 0, 0, 0);
        for (i, ch) in "open https://a.co ok".chars().enumerate() {
            screen.row_mut(1)[i] = term_cells::Cell {
                content: ch as u32,
                style: white_style,
                width: 1,
                _pad: 0,
            };
        }
        let link = ResolvedTerminalLink {
            kind: LinkKind::WebUrl("https://a.co".to_owned()),
            raw: "https://a.co".to_owned(),
            resolved_file: None,
            origin: LinkOrigin::Local,
            cell_spans: vec![LogicalCellSpan {
                row: 1,
                col_start: 5,
                col_end: 17,
            }],
            from_osc8: false,
        };
        let base = Arc::new(screen);
        let accented = apply_link_underlines_to_screen(&base, &link, [0.2, 0.6, 1.0, 1.0], 1);
        assert_ne!(accented.generation, base.generation);
        assert_eq!(accented.row_gen[0], base.row_gen[0]);
        assert_eq!(accented.row_gen[1], accented.generation);
        assert_eq!(accented.row_gen[2], base.row_gen[2]);

        for col in 0..20 {
            let cell = accented.row(1)[col];
            let st = accented.cell_style(&cell);
            if (5..17).contains(&col) {
                assert_eq!(attrs::underline(st.attrs), attrs::UNDERLINE_SINGLE);
                assert_ne!(st.attrs & attrs::UNDERLINE_COLOR, 0);
                assert_ne!(st.ul, 0);
            } else {
                assert_eq!(attrs::underline(st.attrs), attrs::UNDERLINE_NONE);
            }
        }
    }

    #[test]
    fn remote_file_without_fetcher_posts_actionable_notice_instead_of_opening_local_path() {
        let dir = crate::app::control::tests::private_dir("remote-file-link");
        let mut app = crate::app::control::tests::test_app(&dir.0);
        let target = FileRefTarget {
            path: "/etc/hosts".to_owned(),
            line: Some(1),
            col: None,
            end_line: None,
            host: Some("buildbox".to_owned()),
        };
        app.activate_link(
            None,
            LinkKind::FileRef(target),
            "/etc/hosts:1",
            None,
            LinkOrigin::Remote {
                host: "buildbox".to_owned(),
            },
            None,
            false,
        );
        assert!(!app.viewer.is_open());
        let (pill, _) = app.status_bar_notice().expect("remote file notice");
        assert!(pill.contains("buildbox"), "expected host in notice: {pill}");
    }

    #[test]
    fn remote_file_with_custom_fetcher_opens_viewer_modal() {
        struct MockFetcher;
        impl crate::links::RemoteFileFetcher for MockFetcher {
            fn fetch_file(&self, host: &str, path: &str, _max: u64) -> Result<Vec<u8>, String> {
                Ok(format!("# From {host}\n\nLoaded `{path}`.\n").into_bytes())
            }
        }

        let dir = crate::app::control::tests::private_dir("remote-fetch");
        let mut app = crate::app::control::tests::test_app(&dir.0);
        app.remote_file_fetcher = Some(Box::new(MockFetcher));
        let target = FileRefTarget {
            path: "/srv/docs/notes.md".to_owned(),
            line: None,
            col: None,
            end_line: None,
            host: Some("buildbox".to_owned()),
        };
        app.activate_link(
            None,
            LinkKind::FileRef(target),
            "/srv/docs/notes.md",
            None,
            LinkOrigin::Remote {
                host: "buildbox".to_owned(),
            },
            None,
            false,
        );
        assert!(app.viewer.is_open());
        assert_eq!(app.viewer.active_mode_str(), Some("markdown"));
    }

    #[test]
    fn remote_oauth_loopback_shows_notice_by_default_and_forwards_only_when_enabled() {
        use crate::links::{LoopbackForwardHandle, RemoteLoopbackBridge};
        use std::sync::{Arc, Mutex};

        struct RecordingBridge {
            calls: Arc<Mutex<Vec<(String, String, u16)>>>,
            cleanups: Arc<Mutex<usize>>,
        }
        impl RemoteLoopbackBridge for RecordingBridge {
            fn ensure_forward(
                &mut self,
                host: &str,
                loopback_host: &str,
                port: u16,
            ) -> Result<LoopbackForwardHandle, String> {
                self.calls.lock().expect("lock").push((
                    host.to_owned(),
                    loopback_host.to_owned(),
                    port,
                ));
                Ok(LoopbackForwardHandle {
                    host: host.to_owned(),
                    port,
                    pid: Some(4242),
                    reused: false,
                })
            }
            fn cleanup(&mut self) {
                *self.cleanups.lock().expect("lock") += 1;
            }
        }

        let dir = crate::app::control::tests::private_dir("remote-oauth");
        let mut app = crate::app::control::tests::test_app(&dir.0);
        let calls = Arc::new(Mutex::new(Vec::new()));
        let cleanups = Arc::new(Mutex::new(0usize));
        app.loopback_bridge = Box::new(RecordingBridge {
            calls: Arc::clone(&calls),
            cleanups: Arc::clone(&cleanups),
        });
        app.url_opener = |_| Ok(());

        let oauth_url =
            "https://auth.example.com/authorize?redirect_uri=http%3A%2F%2F127.0.0.1%3A41923%2Fcb";

        // Default (`remote_oauth_ssh_forward == false`): opens locally, does NOT invoke bridge,
        // and posts an actionable dock notice naming host & port.
        assert!(!app.live_config.links.remote_oauth_ssh_forward);
        app.activate_link(
            None,
            LinkKind::WebUrl(oauth_url.to_owned()),
            oauth_url,
            None,
            LinkOrigin::Remote {
                host: "buildbox".to_owned(),
            },
            None,
            false,
        );
        assert!(calls.lock().expect("lock").is_empty());
        let (pill, _) = app.status_bar_notice().expect("oauth notice");
        assert!(
            pill.contains("buildbox") && pill.contains("41923"),
            "{pill}"
        );

        // Opt-in (`remote_oauth_ssh_forward == true`): invokes RemoteLoopbackBridge with
        // (host, loopback_host, port).
        app.live_config.links.remote_oauth_ssh_forward = true;
        app.activate_link(
            None,
            LinkKind::WebUrl(oauth_url.to_owned()),
            oauth_url,
            None,
            LinkOrigin::Remote {
                host: "buildbox".to_owned(),
            },
            None,
            false,
        );
        assert_eq!(
            *calls.lock().expect("lock"),
            vec![("buildbox".to_owned(), "127.0.0.1".to_owned(), 41923)]
        );
        let (fwd_pill, _) = app.status_bar_notice().expect("oauth fwd notice");
        assert!(
            fwd_pill.contains("FWD") && fwd_pill.contains("buildbox") && fwd_pill.contains("41923"),
            "{fwd_pill}"
        );

        // Toggling `links.remote_oauth_ssh_forward` back to `false` via live config cleans up
        // active SSH loopback tunnels immediately.
        let mut disabled = app.live_config.clone();
        disabled.links.remote_oauth_ssh_forward = false;
        app.apply_live_config_inner(disabled, false, false)
            .expect("apply disabled config");
        assert!(*cleanups.lock().expect("lock") >= 1);
    }

    #[test]
    fn local_osc7_hostname_file_ref_opens_locally_while_foreign_host_stays_remote() {
        let dir = crate::app::control::tests::private_dir("local-osc7-host");
        let file = dir.0.join("hello.rs");
        std::fs::write(&file, "fn main() {}\n").expect("write hello.rs");
        let mut app = crate::app::control::tests::test_app(&dir.0);

        let local_host = local_machine_hostname().unwrap_or("localhost").to_owned();
        let target = FileRefTarget {
            path: file.display().to_string(),
            line: Some(1),
            col: None,
            end_line: None,
            host: Some(local_host),
        };
        app.activate_link(
            None,
            LinkKind::FileRef(target),
            "hello.rs:1",
            None,
            LinkOrigin::Local,
            None,
            false,
        );
        assert!(
            app.viewer.is_open(),
            "local file://HOSTNAME URI must open in local File Viewer"
        );
        app.viewer.close();

        let foreign_target = FileRefTarget {
            path: file.display().to_string(),
            line: Some(1),
            col: None,
            end_line: None,
            host: Some("definitely-foreign-host-9999".to_owned()),
        };
        app.activate_link(
            None,
            LinkKind::FileRef(foreign_target),
            "hello.rs:1",
            None,
            LinkOrigin::Local,
            None,
            false,
        );
        assert!(
            !app.viewer.is_open(),
            "foreign hostname must remain treated as remote"
        );
    }
}
