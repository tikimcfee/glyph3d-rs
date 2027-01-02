//! Host OS clipboard & Wayland selection integration, asynchronous paste read draining,
//! Stage UI text-input clipboard chords, and terminal selection / `OSC 52` side-effect draining.

use std::collections::HashMap;

use glyph_port::SurfaceInput;
use glyph_wm::{OutputId, SurfaceId};
use term_session::ClipboardWrite;

use super::route::UiTextChord;
use crate::app::{PasteTarget, StageApp};
use crate::clipboard::ClipboardTarget;
use crate::palette::PaletteOutcome;
use crate::providers::HostProvider;

/// Two-phase batch of terminal selection and clipboard side effects collected while borrowing
/// `self.providers` mutably, then applied to Stage's screens, clipboard, and Wayland seat.
#[derive(Default)]
struct TerminalSideEffectsBatch {
    selection_dirty_surfaces: Vec<SurfaceId>,
    copy_on_select_texts: Vec<String>,
    middle_paste_surfaces: Vec<SurfaceId>,
    osc52_writes: Vec<ClipboardWrite>,
}

impl TerminalSideEffectsBatch {
    fn collect(
        providers: &mut HashMap<SurfaceId, HostProvider>,
        focused_surface: Option<SurfaceId>,
    ) -> Self {
        let mut batch = Self::default();
        for (&sid, provider) in providers {
            if let HostProvider::Terminal(term) = provider {
                if term.take_selection_dirty() {
                    batch.selection_dirty_surfaces.push(sid);
                }
                if let Some(text) = term.take_copy_on_select() {
                    batch.copy_on_select_texts.push(text);
                }
                if term.take_middle_paste_request() {
                    batch.middle_paste_surfaces.push(sid);
                }
                let writes = term.take_clipboard_writes();
                if focused_surface == Some(sid) {
                    batch.osc52_writes.extend(writes);
                }
            }
        }
        batch
    }
}

/// Flatten newlines/tabs and drop other control characters when pasting into a single-line
/// Stage UI text input (palette, Settings, Guide, or File Viewer search).
pub(in crate::app) fn sanitize_single_line_paste(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut chars = text.chars().peekable();
    while let Some(ch) = chars.next() {
        match ch {
            '\r' => {
                if chars.peek() == Some(&'\n') {
                    chars.next();
                }
                out.push(' ');
            }
            '\n' | '\t' => out.push(' '),
            c if c.is_control() => {}
            c => out.push(c),
        }
    }
    out
}

impl StageApp {
    /// Write text copied from Stage (terminal selection, UI text field, or OSC 52 `"c"`) to the
    /// host OS clipboard, publish it to nested Wayland clients, and sync to any focused remote
    /// stream pane.
    pub(in crate::app) fn write_stage_clipboard(&mut self, text: String) {
        if text.is_empty() {
            return;
        }
        if let Some(cb) = self.clipboard.as_mut() {
            cb.write_from_stage(text.clone());
        }
        self.sync_clipboard_to_focused_remote(&text, None);
        self.wayland
            .send(glyph_wayland::WaylandCommand::SetSelection { text });
    }

    /// Push `text` into the currently keyboard-focused [`HostProvider::RemoteStream`] pane (unless
    /// `exclude` matches that pane, preventing echo loops when the write originated from it).
    pub(in crate::app) fn sync_clipboard_to_focused_remote(
        &mut self,
        text: &str,
        exclude: Option<SurfaceId>,
    ) {
        if text.is_empty() {
            return;
        }
        let Some(win_id) = self.wm.seat.keyboard_focus else {
            return;
        };
        let Some(sid) = self.wm.windows.get(&win_id).map(|w| w.surface) else {
            return;
        };
        if exclude == Some(sid) {
            return;
        }
        if let Some(HostProvider::RemoteStream(remote)) = self.providers.get_mut(&sid) {
            remote.sync_host_clipboard(text);
        }
    }

    /// Apply a clipboard write emitted by an external pane (`ExternalRing` or `RemoteStream`),
    /// gated strictly on `sid` being the currently keyboard-focused surface on an OS-focused
    /// Stage window so background panes or unfocused Stage windows can never clobber the host
    /// clipboard.
    pub(in crate::app) fn apply_pane_clipboard_write(
        &mut self,
        sid: SurfaceId,
        text: String,
        primary: bool,
    ) -> bool {
        if text.is_empty() {
            return false;
        }
        let Some(win_id) = self.wm.seat.keyboard_focus else {
            return false;
        };
        let focused_sid = self.wm.windows.get(&win_id).map(|w| w.surface);
        if focused_sid != Some(sid) {
            return false;
        }
        if !self.screens.is_empty() && self.app_os_focused_output != self.output_of_window(win_id) {
            return false;
        }
        if primary {
            if let Some(cb) = self.clipboard.as_mut() {
                cb.set_primary_text(text);
            }
            return true;
        }
        if let Some(cb) = self.clipboard.as_mut() {
            cb.on_guest_selection(text.clone());
        }
        self.sync_clipboard_to_focused_remote(&text, Some(sid));
        self.wayland
            .send(glyph_wayland::WaylandCommand::SetSelection { text });
        true
    }

    /// Queue a non-blocking OS clipboard / Linux `PRIMARY` read whose completion is routed to
    /// `target` inside [`Self::drain_clipboard_reads`].
    pub(in crate::app) fn queue_clipboard_paste(
        &mut self,
        target: PasteTarget,
        clipboard_target: ClipboardTarget,
    ) {
        let Some(cb) = self.clipboard.as_mut() else {
            return;
        };
        if self.pending_paste_reqs.len() >= 32 {
            self.pending_paste_reqs.clear();
        }
        let req_id = self.next_clipboard_req_id;
        self.next_clipboard_req_id = self.next_clipboard_req_id.wrapping_add(1).max(1);
        self.pending_paste_reqs.insert(req_id, target);
        if clipboard_target == ClipboardTarget::Clipboard {
            cb.request_read(req_id);
        } else {
            cb.request_read_target(req_id, clipboard_target);
        }
    }

    /// Drain completed non-blocking clipboard reads and deliver them to the target UI input or
    /// terminal surface. Returns `true` when any UI or surface state changed.
    pub(in crate::app) fn drain_clipboard_reads(&mut self) -> bool {
        let Some(cb) = self.clipboard.as_mut() else {
            return false;
        };
        let results = cb.drain_read_results();
        if results.is_empty() {
            return false;
        }
        let mut changed = false;
        for res in results {
            let Some(target) = self.pending_paste_reqs.remove(&res.req_id) else {
                continue;
            };
            let Some(text) = res.text else {
                continue;
            };
            if text.is_empty() {
                continue;
            }
            match target {
                PasteTarget::Palette => {
                    if self.palette.is_open() {
                        let clean = sanitize_single_line_paste(&text);
                        if !clean.is_empty()
                            && self.palette.handle_text(&clean) == PaletteOutcome::Updated
                        {
                            changed = true;
                        }
                    }
                }
                PasteTarget::SpawnModal => {
                    if self.spawn_modal.is_open() {
                        let clean = sanitize_single_line_paste(&text);
                        if !clean.is_empty() {
                            let outcome = self.spawn_modal.insert_text(&clean);
                            self.apply_spawn_modal_outcome(outcome);
                            changed = true;
                        }
                    }
                }
                PasteTarget::ViewerSearch => {
                    if self.viewer.is_open() && self.viewer.is_search_focused() {
                        let clean = sanitize_single_line_paste(&text);
                        if !clean.is_empty() {
                            let outcome = self.viewer.handle_text(&clean);
                            let out = self.viewer_owner().or_else(|| self.active_overlay_output());
                            self.apply_viewer_outcome_opt(out, outcome);
                            changed = true;
                        }
                    }
                }
                PasteTarget::GuideSearch => {
                    if self.guide.is_open() && self.guide.is_search_focused() {
                        let clean = sanitize_single_line_paste(&text);
                        if !clean.is_empty() {
                            let outcome = self.guide.handle_text(&clean);
                            let out = self.guide_owner().or_else(|| self.active_overlay_output());
                            self.apply_guide_outcome_opt(out, outcome);
                            changed = true;
                        }
                    }
                }
                PasteTarget::SettingsText => {
                    if self.settings.is_open()
                        && !self.settings.is_recording()
                        && (self.settings.is_editing_text() || self.settings.is_search_focused())
                    {
                        let clean = sanitize_single_line_paste(&text);
                        if !clean.is_empty() {
                            let outcome = self.settings.handle_text(&clean);
                            self.apply_settings_outcome(outcome);
                            changed = true;
                        }
                    }
                }
                PasteTarget::Surface(surface) => {
                    if self.providers.contains_key(&surface) {
                        self.route_surface_events(vec![(surface, SurfaceInput::Paste(text))]);
                        changed = true;
                    }
                }
            }
        }
        if changed {
            self.screens.mark_redraw_all();
        }
        changed
    }

    /// Copy the focused terminal's active selection to the clipboard and automatically clear the
    /// selection highlight.
    pub(in crate::app) fn handle_host_copy(&mut self) {
        let Some(win_id) = self.wm.seat.keyboard_focus else {
            return;
        };
        let Some(surface) = self.wm.windows.get(&win_id).map(|w| w.surface) else {
            return;
        };
        let copied = match self.providers.get_mut(&surface) {
            Some(HostProvider::Terminal(term)) => term.copy_and_clear_selection(),
            Some(HostProvider::AgentChat(chat)) => chat.copy_active_selection(),
            _ => None,
        };
        if let Some(text) = copied {
            self.write_stage_clipboard(text);
            self.screens.mark_redraw_all();
        }
    }

    /// Queue an asynchronous OS clipboard paste into the focused paste-capable surface
    /// (`Terminal`, `ExternalRing`, or `RemoteStream`).
    pub(in crate::app) fn handle_host_paste(&mut self) {
        let Some(win_id) = self.wm.seat.keyboard_focus else {
            return;
        };
        let Some(surface) = self.wm.windows.get(&win_id).map(|w| w.surface) else {
            return;
        };
        if self
            .providers
            .get(&surface)
            .is_some_and(HostProvider::accepts_host_paste)
        {
            self.queue_clipboard_paste(PasteTarget::Surface(surface), ClipboardTarget::Clipboard);
        }
    }

    /// Apply a clipboard or line-editing chord to whichever Stage UI text input is focused on
    /// `output_id`.
    pub(super) fn handle_ui_text_chord(&mut self, output_id: OutputId, chord: UiTextChord) {
        let Some(target) = self.active_ui_text_target_on(output_id) else {
            return;
        };
        let read_target_text = |app: &Self| -> String {
            match target {
                PasteTarget::Palette => app.palette.query_text().to_owned(),
                PasteTarget::SpawnModal => app.spawn_modal.active_text().to_owned(),
                PasteTarget::ViewerSearch => app.viewer.search_query().to_owned(),
                PasteTarget::GuideSearch => app.guide.search_query().to_owned(),
                PasteTarget::SettingsText => app.settings.active_text().unwrap_or("").to_owned(),
                PasteTarget::Surface(_) => String::new(),
            }
        };
        let clear_target = |app: &mut Self| match target {
            PasteTarget::Palette => {
                if app.palette.clear_query() == PaletteOutcome::Updated {
                    app.screens.mark_redraw(output_id);
                }
            }
            PasteTarget::SpawnModal => {
                let outcome = app.spawn_modal.clear_active_field();
                app.apply_spawn_modal_outcome(outcome);
            }
            PasteTarget::ViewerSearch => {
                let outcome = app.viewer.clear_search_query();
                app.apply_viewer_outcome(output_id, outcome);
            }
            PasteTarget::GuideSearch => {
                let outcome = app.guide.clear_search_query();
                app.apply_guide_outcome(output_id, outcome);
            }
            PasteTarget::SettingsText => {
                let outcome = app.settings.clear_active_text();
                app.apply_settings_outcome(outcome);
            }
            PasteTarget::Surface(_) => {}
        };
        match chord {
            UiTextChord::Copy => {
                let text = read_target_text(self);
                if !text.is_empty() {
                    self.write_stage_clipboard(text);
                }
            }
            UiTextChord::Cut => {
                let text = read_target_text(self);
                if !text.is_empty() {
                    self.write_stage_clipboard(text);
                }
                clear_target(self);
            }
            UiTextChord::ClearLine => {
                clear_target(self);
            }
            UiTextChord::Paste => {
                self.queue_clipboard_paste(target, ClipboardTarget::Clipboard);
            }
            UiTextChord::SelectAll => {}
        }
    }

    /// Drain selection redraw flags, `copy_on_select`, middle-click `PRIMARY` paste requests, and
    /// `OSC 52` clipboard writes from all live/waiting terminal providers.
    ///
    /// Security isolation: `OSC 52` clipboard writes are drained from every terminal (so stale
    /// writes never accumulate and fire later upon focus), but only writes from the currently
    /// keyboard-focused terminal are forwarded to the host / nested Wayland clipboard.
    pub(in crate::app) fn drain_terminal_side_effects(&mut self) -> bool {
        let focused_surface = self
            .wm
            .seat
            .keyboard_focus
            .and_then(|win_id| self.wm.windows.get(&win_id))
            .map(|w| w.surface);
        let batch = TerminalSideEffectsBatch::collect(&mut self.providers, focused_surface);

        let mut changed = false;
        for sid in batch.selection_dirty_surfaces {
            changed |= self.mark_surface_output_if_shown(sid);
        }
        for text in batch.copy_on_select_texts {
            #[cfg(target_os = "linux")]
            {
                if let Some(cb) = self.clipboard.as_mut() {
                    cb.set_primary_text(text);
                }
            }
            #[cfg(not(target_os = "linux"))]
            {
                self.write_stage_clipboard(text);
            }
        }
        #[cfg(target_os = "linux")]
        for sid in batch.middle_paste_surfaces {
            self.queue_clipboard_paste(PasteTarget::Surface(sid), ClipboardTarget::Primary);
        }
        #[cfg(not(target_os = "linux"))]
        let _ = batch.middle_paste_surfaces;

        for write in batch.osc52_writes {
            let sel = write.selection.as_str();
            let targets_clipboard = sel.is_empty() || sel.contains('c') || sel.contains('0');
            let targets_primary = sel.contains('p') || sel.contains('s');
            if targets_clipboard {
                if write.text.is_empty() {
                    if let Some(cb) = self.clipboard.as_mut() {
                        cb.clear_target(ClipboardTarget::Clipboard);
                    }
                    self.wayland
                        .send(glyph_wayland::WaylandCommand::SetSelection {
                            text: String::new(),
                        });
                } else {
                    self.write_stage_clipboard(write.text.clone());
                }
            }
            if targets_primary {
                if let Some(cb) = self.clipboard.as_mut() {
                    if write.text.is_empty() {
                        cb.clear_target(ClipboardTarget::Primary);
                    } else {
                        cb.set_primary_text(write.text);
                    }
                }
            }
        }
        changed
    }
}
