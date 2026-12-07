//! The per-wake pump: terminal news, termd state and the agent feeds into the wall.

use std::time::Instant;

use term_cells::Screen;
use wall_core::status::TermdState;
use wall_core::wall::{ScreenFillDelta, TerminalAppeared, Wall};

use term_session::News;

use super::{
    epoch_now_ms,
    lifecycle::{adopt_returned_termd, revive_gone_termd},
    map_panel_role, restored_remote_failure_state, App, Terminals,
};

struct RemoteAttachedItem {
    id: String,
    cols: u16,
    rows: u16,
    conn_state: wall_core::conn::PanelConnState,
    role: term_session::Role,
    restored: bool,
}

struct RemoteAttachFailedItem {
    id: String,
    error: term_session::RemoteAttachError,
    restored: bool,
}

#[derive(Default)]
struct SessionNewsOutcome {
    heard: bool,
    ui_heard: bool,
    ended_any: bool,
    remote_attached: Vec<RemoteAttachedItem>,
    remote_attach_failed: Vec<RemoteAttachFailedItem>,
}

fn apply_session_news<'a>(
    wall: &mut Wall,
    news: Vec<News>,
    now_ms: u64,
    screen_for: impl Fn(&str) -> Option<&'a Screen>,
    mut on_scrolled: impl FnMut(&str, u32, bool, bool, bool),
    mut on_unmounted: impl FnMut(&str),
) -> SessionNewsOutcome {
    let mut out = SessionNewsOutcome::default();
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
                if let Some(screen) = screen_for(&id) {
                    on_scrolled(
                        &id,
                        scrolled_top,
                        resized,
                        within_margins,
                        screen.modes.alt_screen,
                    );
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
                    out.heard |= meta_changed;
                    if wall.model().generation() != gen_before {
                        out.ui_heard = true;
                    }
                }
            }
            News::Resized { id, cols, rows } => {
                wall.terminal_resized(&id, u32::from(cols), u32::from(rows));
                out.heard = true;
                out.ui_heard = true;
            }
            News::Title { id, title } => {
                wall.terminal_title(&id, title);
                out.heard = true;
                out.ui_heard = true;
            }
            News::Modes { id, modes } => {
                wall.terminal_modes(&id, modes);
                out.heard = true;
            }
            News::ConnState { id, state } => {
                if wall.terminal_conn_state(&id, state) {
                    out.heard = true;
                    out.ui_heard = true;
                }
            }
            News::Role { id, role, owner } => {
                log::debug!("terminal {id} role -> {role:?} (owner={owner:?})");
                if wall.terminal_role(&id, map_panel_role(role)) {
                    out.heard = true;
                    out.ui_heard = true;
                }
            }
            News::Reconnecting { planned, reason } => {
                log::warn!("termd reconnecting (planned={planned}): {reason}");
                wall.set_connected(false);
                if planned {
                    wall.on_termd_disconnected(true, now_ms);
                } else {
                    wall.on_termd_holder_waiting(now_ms);
                }
                out.heard = true;
                out.ui_heard = true;
            }
            News::Reconnected { instance, features } => {
                wall.on_termd_welcome(&instance, &features, now_ms);
                wall.set_connected(true);
                out.heard = true;
                out.ui_heard = true;
                out.ended_any = true;
            }
            News::Ended { id } => {
                wall.terminal_ended(&id);
                if wall.model().terminal(&id).is_none() {
                    on_unmounted(&id);
                }
                out.heard = true;
                out.ui_heard = true;
                out.ended_any = true;
            }
            News::Status(doc) => {
                let status_open = wall.store().status_window().open;
                let prev_state = wall.termd().state();
                let prev_terms = wall.termd().doc().map_or(0, |d| d.terminals.len());
                let prev_errors = wall.termd().doc().map_or(0, |d| d.errors.len());
                let _ = wall.on_termd_status(doc, now_ms);
                let next_state = wall.termd().state();
                if next_state == TermdState::Ok {
                    wall.set_connected(true);
                }
                let next_terms = wall.termd().doc().map_or(0, |d| d.terminals.len());
                let next_errors = wall.termd().doc().map_or(0, |d| d.errors.len());
                if status_open
                    || next_state != prev_state
                    || next_terms != prev_terms
                    || next_errors != prev_errors
                {
                    out.heard = true;
                    out.ui_heard = true;
                }
            }
            News::Disconnected { code, message } => {
                log::error!("termd is gone (code={code:?}): {message}");
                wall.set_connected(false);
                match code.as_deref() {
                    Some(term_session::code::BRAIN_FAILED) => wall.on_termd_brain_failed(now_ms),
                    Some(term_session::code::HOLDER_LOST) => wall.on_termd_socket_absent(now_ms),
                    Some(term_session::code::UNAVAILABLE) => {
                        wall.on_termd_socket_unreachable(now_ms)
                    }
                    // A namespace that left on purpose (`exiting`, or close after `daemon.exiting`)
                    // is distinguished from unexpected loss inside `TermdStatus::on_gone`.
                    _ => wall.on_termd_gone(now_ms),
                }
                out.heard = true;
                out.ui_heard = true;
            }
            News::RemoteAttached {
                id,
                cols,
                rows,
                conn_state,
                role,
                restored,
            } => {
                out.remote_attached.push(RemoteAttachedItem {
                    id,
                    cols,
                    rows,
                    conn_state,
                    role,
                    restored,
                });
                out.heard = true;
                out.ui_heard = true;
            }
            News::RemoteAttachFailed {
                id,
                error,
                restored,
            } => {
                out.remote_attach_failed.push(RemoteAttachFailedItem {
                    id,
                    error,
                    restored,
                });
                out.heard = true;
                out.ui_heard = true;
            }
            News::Notice { id, message } => {
                let label = wall.model().name_of(&id);
                wall.notify(&format!("{label}: {message}"));
                out.heard = true;
                out.ui_heard = true;
            }
        }
    }
    out
}

impl App {
    /// Take in what the terminals' reader thread queued.
    pub(super) fn pump(&mut self, request_redraw: bool) {
        let _perf = self.perf.pump_scope();
        let mut changed = false;
        let mut heard = false;
        let mut ui_heard = false;
        let mut ended_any = false;
        if let (Some(wall), Some(Terminals::Live(sessions))) = (&mut self.wall, &mut self.terms) {
            if let Some(ref rx) = self.mux_socket_rx {
                if let Ok(found) = rx.try_recv() {
                    self.mux_socket_rx = None;
                    if let Some(path) = found {
                        sessions.set_remote_mux_socket(path);
                    }
                }
            }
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
            let now_ms = epoch_now_ms();
            let news_out = apply_session_news(
                wall,
                news,
                now_ms,
                |id| sessions.screen(id),
                |id, scrolled_top, resized, within_margins, alt_screen| {
                    if let Some(agents) = &mut self.agents {
                        agents.note_terminal_scrolled(
                            id,
                            scrolled_top,
                            resized,
                            within_margins,
                            alt_screen,
                        );
                    }
                },
                |id| {
                    self.render_ids
                        .remove_from(id, self.gfx.as_mut().map(|g| &mut g.renderer));
                },
            );
            heard |= news_out.heard;
            ui_heard |= news_out.ui_heard;
            ended_any |= news_out.ended_any;
            for item in news_out.remote_attached {
                self.pending_remote_attaches.remove(&item.id);
                if wall.model().terminal(&item.id).is_some() {
                    wall.terminal_role(&item.id, map_panel_role(item.role));
                    wall.terminal_conn_state(&item.id, item.conn_state);
                    wall.terminal_resized(&item.id, u32::from(item.cols), u32::from(item.rows));
                } else {
                    let mut appeared = if item.restored {
                        TerminalAppeared::adopted(
                            item.id.clone(),
                            u32::from(item.cols),
                            u32::from(item.rows),
                        )
                    } else {
                        TerminalAppeared::new(
                            item.id.clone(),
                            u32::from(item.cols),
                            u32::from(item.rows),
                        )
                    }
                    .with_conn_state(item.conn_state)
                    .with_role(map_panel_role(item.role));
                    if let Some(title) = sessions.default_title_for(&item.id) {
                        appeared = appeared.with_title(title);
                    }
                    wall.terminal_appeared(appeared);
                }
                ended_any = true;
            }
            for item in news_out.remote_attach_failed {
                let pending = self.pending_remote_attaches.remove(&item.id);
                if item.restored {
                    let fail_state = restored_remote_failure_state(&item.id, &item.error, now_ms);
                    if wall.model().terminal(&item.id).is_some() {
                        wall.terminal_conn_state(&item.id, fail_state);
                    } else {
                        let mut appeared = TerminalAppeared::adopted(item.id.clone(), 80, 24)
                            .with_role(wall_core::conn::PanelRole::Attach)
                            .with_conn_state(fail_state);
                        if let Some(title) = sessions.default_title_for(&item.id) {
                            appeared = appeared.with_title(title);
                        }
                        wall.terminal_appeared(appeared);
                    }
                } else if item.error.allows_unlinked_fallback() {
                    if let Some(fb) = pending
                        .and_then(|p| p.unlinked_fallback_argv.map(|argv| (argv, p.cols, p.rows)))
                    {
                        let (fallback_argv, cols, rows) = fb;
                        log::info!(
                            "remote mux attach of {} unavailable ({}); falling back to unlinked attach shell",
                            item.id,
                            item.error
                        );
                        revive_gone_termd(
                            wall,
                            sessions,
                            &mut self.render_ids,
                            self.gfx.as_mut().map(|g| &mut g.renderer),
                        );
                        match sessions.spawn(
                            Some(fallback_argv),
                            cols.min(u32::from(u16::MAX)) as u16,
                            rows.min(u32::from(u16::MAX)) as u16,
                        ) {
                            Ok((spawn_id, c, r)) => {
                                wall.rekey_pending_spawn(&item.id, &spawn_id);
                                wall.terminal_appeared(TerminalAppeared::new(
                                    spawn_id,
                                    u32::from(c),
                                    u32::from(r),
                                ));
                            }
                            Err(spawn_err) => {
                                wall.cancel_pending_spawn_for(&item.id);
                                log::error!(
                                    "the wall could not attach terminal {}: {spawn_err}",
                                    item.id
                                );
                                wall.notify(&format!("could not attach {}: {spawn_err}", item.id));
                            }
                        }
                    } else if matches!(
                        item.error,
                        term_session::RemoteAttachError::BridgeUnavailable(_)
                    ) {
                        // Direct `terminal.attach <host>/<ns>/<terminal>` while `agent bus run` is
                        // down: missing `mux.sock` is a link state, never a dead failure. Mount in
                        // `Reconnecting(BusDropped)` and keep queued on `SocketWatcher`.
                        let host = wall_core::conn::parse_remote_terminal_id(&item.id)
                            .map(|(h, _, _)| h.to_owned());
                        let recon = wall_core::conn::PanelConnState::Reconnecting {
                            reason: wall_core::conn::ReconnectReason::BusDropped,
                            host,
                        };
                        if wall.model().terminal(&item.id).is_some() {
                            wall.terminal_conn_state(&item.id, recon);
                        } else {
                            let mut appeared = TerminalAppeared::new(item.id.clone(), 80, 24)
                                .with_role(wall_core::conn::PanelRole::Attach)
                                .with_conn_state(recon);
                            if let Some(title) = sessions.default_title_for(&item.id) {
                                appeared = appeared.with_title(title);
                            }
                            wall.terminal_appeared(appeared);
                        }
                        let _ = sessions.attach_remote_restored(&item.id);
                    } else {
                        wall.cancel_pending_spawn_for(&item.id);
                        log::warn!(
                            "could not attach remote terminal {}: {}",
                            item.id,
                            item.error
                        );
                        wall.notify(&format!("could not attach {}: {}", item.id, item.error));
                    }
                } else {
                    wall.cancel_pending_spawn_for(&item.id);
                    log::warn!(
                        "could not attach remote terminal {}: {}",
                        item.id,
                        item.error
                    );
                    wall.notify(&format!("could not attach {}: {}", item.id, item.error));
                }
                ended_any = true;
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
                        if let Some(state) = sessions.conn_state(&id) {
                            appeared = appeared.with_conn_state(state.clone());
                        }
                        if let Some(role) = sessions.role(&id) {
                            appeared = appeared.with_role(map_panel_role(role));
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

    #[test]
    fn session_news_wires_conn_state_reconnecting_disconnected_and_dismissible_ended_into_wall() {
        use wall_core::conn::{LostReason, PanelConnState, PanelExitInfo, ReconnectReason};
        use wall_core::model::WallEffect;
        use wall_core::status::TermdState;
        use wall_core::store::{Storage, WallStore};
        use wall_core::wall::{Wall, WallOptions};

        struct NullStorage;
        impl Storage for NullStorage {
            fn load(&self, _scope: &str) -> std::io::Result<Option<Vec<u8>>> {
                Ok(None)
            }
            fn save(&self, _scope: &str, _bytes: &[u8]) -> std::io::Result<()> {
                Ok(())
            }
        }

        let mut wall = Wall::new(
            WallStore::with_storage(Box::new(NullStorage), "test"),
            WallOptions::default(),
        );
        wall.set_connected(true);
        wall.on_termd_welcome("inst-1", &["raw", "key", "paste"], 1_000);
        wall.terminal_appeared(TerminalAppeared::new("t1", 80, 24));
        wall.terminal_appeared(TerminalAppeared::new("peer-a/rs-wall/t2", 80, 24));
        wall.drain_effects();

        let mut unmounted: Vec<String> = Vec::new();
        let no_screen = |_: &str| None;

        // 1. Primary reconnect: `News::Reconnecting` + `News::ConnState` drive Wall state so
        //    `terminal.retry` succeeds, `terminal.dismiss` refuses local primary reconnecting,
        //    and `termd` enters `Restarting` with `connected == false`.
        let out = apply_session_news(
            &mut wall,
            vec![
                News::Reconnecting {
                    planned: true,
                    reason: "upgrade".into(),
                },
                News::ConnState {
                    id: "t1".into(),
                    state: PanelConnState::Reconnecting {
                        reason: ReconnectReason::TermdRestart,
                        host: None,
                    },
                },
            ],
            2_000,
            no_screen,
            |_, _, _, _, _| {},
            |id| unmounted.push(id.to_owned()),
        );
        assert!(out.heard && out.ui_heard);
        assert!(!wall.model().connected());
        assert_eq!(wall.termd().state(), TermdState::Restarting);
        assert!(matches!(
            wall.model().terminal("t1").unwrap().conn_state,
            PanelConnState::Reconnecting {
                reason: ReconnectReason::TermdRestart,
                host: None,
            }
        ));
        wall.drain_effects();
        let retry_reply = wall.run("terminal.retry t1");
        assert!(!retry_reply.is_err(), "{}", retry_reply.text);
        assert!(wall
            .drain_effects()
            .contains(&WallEffect::RetryTerminal { id: "t1".into() }));
        assert!(
            wall.run("terminal.dismiss t1").is_err(),
            "local primary Reconnecting terminal must not be dismissed"
        );

        // 2. Primary recovers: `News::Reconnected` + `News::ConnState(Live)` restore Live state.
        apply_session_news(
            &mut wall,
            vec![
                News::Reconnected {
                    instance: "inst-1".into(),
                    features: vec!["raw".into(), "key".into(), "paste".into()],
                },
                News::ConnState {
                    id: "t1".into(),
                    state: PanelConnState::Live {
                        instance: "inst-1".into(),
                        generation: 2,
                    },
                },
            ],
            3_000,
            no_screen,
            |_, _, _, _, _| {},
            |id| unmounted.push(id.to_owned()),
        );
        assert!(wall.model().connected());
        assert_eq!(wall.termd().state(), TermdState::Ok);
        assert!(wall.model().terminal("t1").unwrap().conn_state.is_live());
        assert!(wall.run("terminal.retry t1").is_err());

        // 3. `brain_failed`: `News::Disconnected { code: BRAIN_FAILED }` + `News::ConnState(Lost)`
        //    sets `TermdState::Failed` and keeps `t1` mounted in `Lost(BrainFailed)`.
        apply_session_news(
            &mut wall,
            vec![
                News::Disconnected {
                    code: Some(term_session::code::BRAIN_FAILED.into()),
                    message: "brain crashed 5 times".into(),
                },
                News::ConnState {
                    id: "t1".into(),
                    state: PanelConnState::Lost {
                        reason: LostReason::BrainFailed,
                        host: None,
                        detail: "brain crashed 5 times".into(),
                    },
                },
            ],
            4_000,
            no_screen,
            |_, _, _, _, _| {},
            |id| unmounted.push(id.to_owned()),
        );
        assert!(!wall.model().connected());
        assert_eq!(wall.termd().state(), TermdState::Failed);
        assert!(matches!(
            wall.model().terminal("t1").unwrap().conn_state,
            PanelConnState::Lost {
                reason: LostReason::BrainFailed,
                ..
            }
        ));

        // 4. Remote `[exited]` card: `News::ConnState(Ended { dismissible: true })` + `News::Ended`
        //    keeps the panel mounted AND does not invoke `on_unmounted` (keeping render_ids),
        //    and `wall.close` emits `DismissTerminal` (never `KillTerminal`).
        apply_session_news(
            &mut wall,
            vec![
                News::ConnState {
                    id: "peer-a/rs-wall/t2".into(),
                    state: PanelConnState::Ended {
                        exit: Some(PanelExitInfo {
                            code: Some(0),
                            signal: None,
                        }),
                        ended_at_ms: Some(1_796_662_800_000),
                        ended_at_approx: false,
                        dismissible: true,
                    },
                },
                News::Ended {
                    id: "peer-a/rs-wall/t2".into(),
                },
            ],
            5_000,
            no_screen,
            |_, _, _, _, _| {},
            |id| unmounted.push(id.to_owned()),
        );
        assert!(
            wall.model().terminal("peer-a/rs-wall/t2").is_some(),
            "dismissible remote [exited] card must stay mounted across News::Ended"
        );
        assert!(
            unmounted.is_empty(),
            "render_ids must not be freed while dismissible [exited] card remains mounted"
        );
        wall.drain_effects();
        let close_reply = wall.run("wall.close peer-a/rs-wall/t2");
        assert!(!close_reply.is_err(), "{}", close_reply.text);
        let eff = wall.drain_effects();
        assert!(eff.contains(&WallEffect::DismissTerminal {
            id: "peer-a/rs-wall/t2".into(),
        }));
        assert!(!eff
            .iter()
            .any(|e| matches!(e, WallEffect::KillTerminal { .. })));

        // 5. `UNAVAILABLE` and `HOLDER_LOST` route to `Unreachable` and `Absent`/`Lost`.
        apply_session_news(
            &mut wall,
            vec![News::Disconnected {
                code: Some(term_session::code::UNAVAILABLE.into()),
                message: "unsafe socket dir".into(),
            }],
            6_000,
            no_screen,
            |_, _, _, _, _| {},
            |id| unmounted.push(id.to_owned()),
        );
        assert_eq!(wall.termd().state(), TermdState::Unreachable);

        // 6. `News::Role` updates `wall-core` panel role, and `restored_remote_failure_state`
        //    preserves boot-restored panels as `Lost` / dismissible `Ended` cards.
        apply_session_news(
            &mut wall,
            vec![News::Role {
                id: "t1".into(),
                role: term_session::Role::Attach,
                owner: None,
            }],
            7_000,
            no_screen,
            |_, _, _, _, _| {},
            |id| unmounted.push(id.to_owned()),
        );
        assert_eq!(
            wall.model().terminal("t1").unwrap().role,
            wall_core::conn::PanelRole::Attach
        );
        assert!(matches!(
            restored_remote_failure_state(
                "peer-a/rs-wall/t1",
                &term_session::RemoteAttachError::NoHost("not linked".into()),
                7_000,
            ),
            PanelConnState::Lost {
                reason: LostReason::HostUnreachable,
                host: Some(h),
                ..
            } if h == "peer-a"
        ));
        assert!(matches!(
            restored_remote_failure_state(
                "peer-a/rs-wall/t1",
                &term_session::RemoteAttachError::NoTerminal("gone".into()),
                7_000,
            ),
            PanelConnState::Ended {
                ended_at_ms: Some(7_000),
                ended_at_approx: true,
                dismissible: true,
                ..
            }
        ));

        // 7. `News::Notice` surfaces a user-visible notice (e.g. refused `take` before resize).
        apply_session_news(
            &mut wall,
            vec![News::Notice {
                id: "t1".into(),
                message: "owned by another viewer".into(),
            }],
            8_000,
            no_screen,
            |_, _, _, _, _| {},
            |id| unmounted.push(id.to_owned()),
        );
        assert!(
            wall.snapshot()
                .notice
                .as_deref()
                .is_some_and(|s| s.contains("owned by another viewer")),
            "News::Notice must surface in wall notice: {:?}",
            wall.snapshot().notice
        );

        // 8. Missing `mux.sock` (`BridgeUnavailable`) restores as a link state
        //    `Reconnecting(BusDropped)`, never a fatal `Lost` card.
        assert!(matches!(
            restored_remote_failure_state(
                "peer-a/rs-wall/t1",
                &term_session::RemoteAttachError::BridgeUnavailable("bus down".into()),
                8_000,
            ),
            PanelConnState::Reconnecting {
                reason: ReconnectReason::BusDropped,
                host: Some(h),
            } if h == "peer-a"
        ));
    }
}
