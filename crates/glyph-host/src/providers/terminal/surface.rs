//! `SurfaceProvider` implementation for [`TerminalProvider`]: session polling, screen commit
//! tracking, and compositor message handling (`Configure`, `Visibility`, `Focus`, `Input`,
//! `CloseRequested`).

use std::sync::Arc;
use std::time::Instant;

use glyph_port::{CompositorMessage, SurfaceMessage, SurfaceMeta, SurfaceProvider};
use glyph_wm::SurfaceId;
use term_cells::Screen;
use term_session::{PanelConnState, Role};

use super::screen_util::shown_title;
use super::sizing::{configure_to_cells, AttachResizeTrigger};
#[cfg(test)]
use super::MockSent;
use super::{TerminalBackend, TerminalProvider};

/// Snapshot extracted from a live `TerminalSession` during `poll()` before updating
/// `cached_screen` (avoids borrowing `self.backend` across `&mut self`).
struct LivePollUpdate {
    screen_arc: Option<Arc<Screen>>,
    generation: u64,
    scrollback_offset: u64,
    alt_screen: bool,
    fill_delta: Option<term_session::ScreenFillDelta>,
}

impl TerminalProvider {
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
        self.selection.sync_alt_screen(alt_screen);
        self.cached_screen = Arc::clone(&arc);
        self.kept_base = arc;
        if dims_changed {
            self.selection.on_screen_resized(scrollback_offset);
        } else {
            self.selection.sync_after_poll(
                &self.cached_screen,
                scrollback_offset,
                fill_delta.as_ref(),
            );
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
                        self.selection.pending_clipboard_writes.push(write);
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
                    self.sizing.last_sent_cells = (0, 0);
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
                        app_id: None,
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
                    self.sizing.last_sent_cells = (0, 0);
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
                self.selection.sync_alt_screen(alt_screen);
                self.selection.sync_after_poll(
                    &self.cached_screen,
                    scrollback_offset,
                    fill_delta.as_ref(),
                );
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
        if std::mem::take(&mut self.sizing.constraints_dirty) {
            out.push(SurfaceMessage::UpdateMeta {
                surface: self.surface_id,
                title: None,
                app_id: None,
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
                app_id: None,
                urgent,
                constraints: None,
            });
        }
        let cell_dirty = std::mem::take(&mut self.sizing.cell_size_dirty);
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
                self.sizing.last_configure_size = Some((configure.width, configure.height));
                let (cols, rows) =
                    configure_to_cells(configure.width, configure.height, self.sizing.cell_size);
                self.pending_ack = Some(configure.serial);
                self.sizing.desired_cells = (cols, rows);
                if let Some(opts) = self.unborn.as_deref_mut() {
                    opts.cols = cols;
                    opts.rows = rows;
                }
                let from_font_size = std::mem::take(&mut self.sizing.pending_font_size_resize);
                let trigger = if from_font_size {
                    self.font_size_resize_trigger()
                } else {
                    AttachResizeTrigger::PassiveConfigure
                };
                self.send_size(trigger);
            }
            CompositorMessage::Visibility { visible, .. } => {
                if self.last_visible_sent == Some(visible) {
                    return;
                }
                match &mut self.backend {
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
                }
            }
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

    fn set_target_pace_hz(&mut self, hz: u16) {
        self.set_pace_hz(hz);
    }
}
