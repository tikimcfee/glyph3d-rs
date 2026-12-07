//! The per-wake pump: terminal news, termd state and the agent feeds into the wall.

use std::time::Instant;

use wall_core::wall::{ScreenFillDelta, TerminalAppeared};

use term_session::News;

use super::{epoch_now_ms, lifecycle::adopt_returned_termd, App, Terminals};

impl App {
    /// Take in what the terminals' reader thread queued.
    pub(super) fn pump(&mut self, request_redraw: bool) {
        let _perf = self.perf.pump_scope();
        let mut changed = false;
        let mut heard = false;
        let mut ui_heard = false;
        let mut ended_any = false;
        if let (Some(wall), Some(Terminals::Live(sessions))) = (&mut self.wall, &mut self.terms) {
            sessions.set_live_status_updates(wall.store().status_window().open);
            let (sess_changed, news) = sessions.pump();
            changed = sess_changed;
            if changed {
                self.latency.pumped(Instant::now(), |id| {
                    sessions.screen(id).map(|s| s.generation)
                });
            }
            wall.set_agents_extra_connected(sessions.is_extra_connected("agents"));
            // Catch metadata-only scrollback updates (`ViewReply` offset/max or
            // `status_follow` scrollback_rows arriving after `Event::Repaint`).
            // Only request a redraw when a visible scrollback indicator (`viewing || offset > 0`)
            // changes; quiet live-bottom `max` updates must not wake/redraw an idle canvas.
            let mut live_count = 0usize;
            for id in sessions.ids() {
                live_count += 1;
                if let Some(sb) = sessions.scrollback(id) {
                    let next = wall_render::describe::TerminalScrollback {
                        offset: sb.offset,
                        max: sb.max,
                        viewing: sb.viewing,
                    };
                    let prev = self.scrollback_snapshot.get(id).copied();
                    if prev != Some(next) {
                        self.scrollback_snapshot.insert(id.to_owned(), next);
                        let was_visible = prev.is_some_and(|p| p.viewing || p.offset > 0);
                        let now_visible = next.viewing || next.offset > 0;
                        if was_visible || now_visible {
                            changed = true;
                        }
                    }
                }
            }
            if self.scrollback_snapshot.len() != live_count {
                let mut removed_visible = false;
                self.scrollback_snapshot.retain(|id, prev| {
                    let keep = sessions.screen(id).is_some();
                    if !keep && (prev.viewing || prev.offset > 0) {
                        removed_visible = true;
                    }
                    keep
                });
                if removed_visible {
                    changed = true;
                }
            }
            for n in news {
                match n {
                    News::Filled {
                        id,
                        resized,
                        scrolled_top,
                        within_margins,
                        rewritten_cols,
                    } => {
                        wall_render::startup::mark_once("first_repaint_applied");
                        if let Some(screen) = sessions.screen(&id) {
                            if let Some(agents) = &mut self.agents {
                                agents.note_terminal_scrolled(
                                    &id,
                                    scrolled_top,
                                    resized,
                                    within_margins,
                                    screen.modes.alt_screen,
                                );
                            }
                            let gen_before = wall.model().generation();
                            let meta_changed = wall.terminal_screen_filled(
                                &id,
                                screen,
                                ScreenFillDelta {
                                    resized,
                                    scrolled_top,
                                    within_margins,
                                    rewritten_cols: &rewritten_cols,
                                },
                            );
                            heard |= meta_changed;
                            if wall.model().generation() != gen_before {
                                ui_heard = true;
                            }
                        }
                    }
                    News::Resized { id, cols, rows } => {
                        wall.terminal_resized(&id, u32::from(cols), u32::from(rows));
                        heard = true;
                        ui_heard = true;
                    }
                    News::Title { id, title } => {
                        wall.terminal_title(&id, title);
                        heard = true;
                        ui_heard = true;
                    }
                    News::Modes { id, modes } => {
                        wall.terminal_modes(&id, modes);
                        heard = true;
                    }
                    News::ConnState { .. } | News::Role { .. } | News::Reconnecting { .. } => {
                        // Wired into `Wall` panel state and termd status hooks in t115/t116.
                    }
                    News::Ended { id } => {
                        wall.terminal_ended(&id);
                        self.render_ids
                            .remove_from(&id, self.gfx.as_mut().map(|g| &mut g.renderer));
                        heard = true;
                        ui_heard = true;
                        ended_any = true;
                    }
                    News::Status(doc) => {
                        let status_open = wall.store().status_window().open;
                        let prev_state = wall.termd().state();
                        let prev_terms = wall.termd().doc().map_or(0, |d| d.terminals.len());
                        let prev_errors = wall.termd().doc().map_or(0, |d| d.errors.len());
                        let _ = wall.on_termd_status(doc, epoch_now_ms());
                        let next_state = wall.termd().state();
                        let next_terms = wall.termd().doc().map_or(0, |d| d.terminals.len());
                        let next_errors = wall.termd().doc().map_or(0, |d| d.errors.len());
                        if status_open
                            || next_state != prev_state
                            || next_terms != prev_terms
                            || next_errors != prev_errors
                        {
                            heard = true;
                            ui_heard = true;
                        }
                    }
                    News::Disconnected { message, .. } => {
                        log::error!("termd is gone: {message}");
                        wall.set_connected(false);
                        // A namespace that left on purpose is an outage now, not a
                        // restart to wait out; its last status document (handed over
                        // just before this) said which way it left.
                        wall.on_termd_gone(epoch_now_ms());
                        heard = true;
                        ui_heard = true;
                    }
                }
            }
            if adopt_returned_termd(
                wall,
                sessions,
                &mut self.render_ids,
                self.gfx.as_mut().map(|g| &mut g.renderer),
            ) {
                heard = true;
                ui_heard = true;
                ended_any = true;
            }
            for id in sessions.take_external_appeared() {
                match sessions.adopt(&id) {
                    Ok((cols, rows)) => {
                        let mut appeared =
                            TerminalAppeared::adopted(id.clone(), u32::from(cols), u32::from(rows));
                        if let Some(title) = sessions.default_title_for(&id) {
                            appeared = appeared.with_title(title);
                        }
                        wall.terminal_appeared(appeared);
                        heard = true;
                        ui_heard = true;
                    }
                    Err(e) => log::error!("{e}"),
                }
            }
        }
        if ended_any {
            self.refresh_termd_status();
        }
        if heard {
            self.apply_effects();
        }
        let mut agents_changed = false;
        let mut agents_ui_relevant = false;
        let now_ms = self.now_ms();
        let visible = self.agents_see_window();
        if let (Some(wall), Some(agents)) = (&mut self.wall, &mut self.agents) {
            if agents.has_open_views(wall) {
                if let Some(Terminals::Live(sessions)) = &self.terms {
                    agents.sync_sessions(sessions);
                }
            }
            agents.set_topbar_badge_shown(!wall.fullscreen().active());
            agents.set_visible(visible);
            agents_changed = agents.pump(wall, now_ms);
            if let Some(msg) = agents.take_notice() {
                wall.notify(&msg);
            }
            if agents_changed {
                agents_ui_relevant = wall.store().sidebar().open
                    || wall.palette_open()
                    || wall.fleet_panel().open
                    || !wall.fullscreen().active()
                    || agents.has_open_views(wall);
            }
        }
        if let (Some(wall), Some(fp)) = (&mut self.wall, &mut self.focus_publisher) {
            let fp_changed = fp.update(wall);
            agents_changed |= fp_changed;
            agents_ui_relevant |= fp_changed;
        }
        if agents_changed {
            self.apply_effects();
        }
        if ui_heard || agents_ui_relevant {
            self.ui_epoch += 1;
        }
        if request_redraw && (changed || heard || agents_changed) {
            self.redraw();
        }
    }

    /// Whether the host window is currently visible on screen (not OS-occluded and not minimised
    /// or zero-sized). Independent of key-window focus (`WindowEvent::Focused`) and swapchain
    /// `Cst::Timeout` / `Cst::Occluded` draw throttling.
    fn is_window_visible(&self) -> bool {
        window_is_visible(
            self.window_occluded,
            self.win.is_minimized_or_zero(),
            self.gfx
                .as_ref()
                .is_some_and(|g| g.window.is_minimized() == Some(true)),
        )
    }

    /// Whether the agents feed takes the window as visible: it is, or
    /// `GLYPH_WALL_VISIBILITY=always` says to act as if it were.
    fn agents_see_window(&self) -> bool {
        self.agents_ignore_visibility || self.is_window_visible()
    }

    /// `app.where`'s `window` line: the window's visibility now, how many times it has been
    /// covered since it opened, and whether the agents feed follows it.
    pub(super) fn window_where_line(&self) -> String {
        format!(
            "window visible={} occluded={} covered={} agents_feed={}",
            u8::from(self.is_window_visible()),
            u8::from(self.window_occluded),
            self.times_covered,
            if self.agents_ignore_visibility {
                "always"
            } else {
                "window"
            }
        )
    }

    /// Push window visibility transitions to [`WallAgents`] immediately (without waiting for a
    /// redraw) so minimising or occluding an idle wall tears down pixel-only feeds at once and
    /// restoring visibility kicks off its single fresh read right away.
    pub(super) fn sync_agents_visibility(&mut self) {
        let visible = self.agents_see_window();
        let now_ms = self.now_ms();
        let mut agents_changed = false;
        if let (Some(wall), Some(agents)) = (&mut self.wall, &mut self.agents) {
            if agents.is_visible() == visible {
                return;
            }
            agents.set_visible(visible);
            agents_changed = agents.pump(wall, now_ms);
            if let Some(msg) = agents.take_notice() {
                wall.notify(&msg);
            }
        }
        if agents_changed {
            self.apply_effects();
            self.ui_epoch += 1;
        }
    }
}

/// `GLYPH_WALL_VISIBILITY`'s value: `always` keeps the agents feed running while the window is
/// covered or minimised, for smoke scripts on a person's desktop, where any window may cover
/// theirs; unset, empty or `window` leaves the feed following the window. Any other value is
/// an `Err` with the warning to print: the caller falls back to following the window, so a
/// typo is said out loud rather than bringing back a covered smoke's failures in silence.
pub(super) fn agents_ignore_visibility(value: Option<&str>) -> Result<bool, String> {
    match value.map(str::trim) {
        None | Some("") => Ok(false),
        Some(v) if v.eq_ignore_ascii_case("window") => Ok(false),
        Some(v) if v.eq_ignore_ascii_case("always") => Ok(true),
        Some(v) => Err(format!(
            "wall: GLYPH_WALL_VISIBILITY={v:?} is not `always` or `window`; \
             the agents feed follows the window (it stops while the window is covered)"
        )),
    }
}

/// Whether the host window is currently visible on screen (not occluded and not minimised or
/// zero-sized). Independent of key-window focus (`WindowEvent::Focused`).
fn window_is_visible(occluded: bool, minimized_or_zero: bool, window_minimized: bool) -> bool {
    !occluded && !minimized_or_zero && !window_minimized
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn window_visibility_tracks_occlusion_and_minimise() {
        assert!(window_is_visible(false, false, false));
        assert!(!window_is_visible(true, false, false));
        assert!(!window_is_visible(false, true, false));
        assert!(!window_is_visible(false, false, true));
        assert!(!window_is_visible(true, true, true));
    }

    #[test]
    fn only_glyph_wall_visibility_always_keeps_the_agents_feed_on_a_hidden_window() {
        assert_eq!(agents_ignore_visibility(Some("always")), Ok(true));
        assert_eq!(agents_ignore_visibility(Some("ALWAYS")), Ok(true));
        assert_eq!(agents_ignore_visibility(Some(" always ")), Ok(true));
        assert_eq!(agents_ignore_visibility(None), Ok(false));
        assert_eq!(agents_ignore_visibility(Some("")), Ok(false));
        assert_eq!(agents_ignore_visibility(Some("window")), Ok(false));
        assert_eq!(agents_ignore_visibility(Some(" Window ")), Ok(false));
        // Anything else is said out loud, naming the value and what the wall does instead.
        for typo in ["alwyas", "yes", "1", "true", "always,"] {
            let warning = agents_ignore_visibility(Some(typo)).expect_err(typo);
            assert!(
                warning.contains(&format!("{typo:?}")) && warning.contains("follows the window"),
                "{typo}: {warning}"
            );
        }
    }
}
