//! Carrying out the wall's effects: termd requests, clipboard, cursor, URLs.

use std::time::Instant;

use wall_core::model::WallEffect;
use wall_core::wall::TerminalAppeared;

use super::{lifecycle::revive_gone_termd, App, PendingRemoteFallback, Terminals};

/// Launch a scheme-checked external URL (`http`, `https`, `mailto`) via the OS handler
/// (`open` on macOS, `xdg-open` on other Unix platforms) without blocking the event loop.
fn open_external_url(url: &str) {
    if !wall_core::links::is_allowed_url_scheme(url) {
        log::warn!("refused to open URL with disallowed scheme: {url:?}");
        return;
    }
    #[cfg(target_os = "macos")]
    let program = "open";
    #[cfg(not(target_os = "macos"))]
    let program = "xdg-open";
    match std::process::Command::new(program)
        .arg(url)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn()
    {
        Ok(_) => log::debug!("opened external URL via {program}: {url}"),
        Err(err) => log::warn!("could not launch {program} for {url}: {err}"),
    }
}

impl App {
    /// Carry out what the wall asked for, until it asks for nothing more.
    pub(super) fn apply_effects(&mut self) {
        // An effect's result can make the wall ask again (a spawned terminal
        // lands and is framed); a handful of rounds settles it.
        for _ in 0..8 {
            let Some(wall) = &mut self.wall else { return };
            let effects = wall.drain_effects();
            if effects.is_empty() {
                return;
            }
            for effect in effects {
                self.apply(effect);
            }
        }
        log::warn!("the wall kept asking for more after eight rounds of effects; leaving the rest for the next event");
    }

    fn apply(&mut self, effect: WallEffect) {
        let effect = match effect {
            WallEffect::WriteClipboard { text } => {
                self.write_clipboard(text);
                return;
            }
            WallEffect::ReadClipboard { target } => {
                let now_ms = self.now_ms();
                if let (Some(text), Some(wall)) = (self.read_clipboard(), &mut self.wall) {
                    wall.set_now_ms(now_ms);
                    wall.deliver_clipboard(&target, &text);
                }
                return;
            }
            WallEffect::OpenUrl { url } => {
                open_external_url(&url);
                return;
            }
            WallEffect::SpawnAgent { request } => {
                // The bus starts it; its terminal arrives as every new agent's does.
                if let Some(wall) = &mut self.wall {
                    match &mut self.agents {
                        Some(agents) => agents.spawn_agent(wall, request),
                        None => wall.agent_spawn_failed(
                            &request.name,
                            &request.host,
                            "the wall runs without the agent bus",
                        ),
                    }
                }
                return;
            }
            WallEffect::SwitchMode { to, tree } => {
                let ns = self.persistent_ns.clone().unwrap_or_default();
                let started = crate::run_mode::start_switch(to, &tree, &ns);
                if let Some(wall) = &mut self.wall {
                    let line = match started {
                        // The script's own first word, when it beat this, says more.
                        Ok(id) => wall
                            .run_mode()
                            .switching
                            .as_ref()
                            .is_some_and(|s| s.progress.is_none())
                            .then(|| {
                                format!(
                                    "wall.mode report started in g3d --ns {} terminal {id}",
                                    crate::run_mode::HOST_NS
                                )
                            }),
                        Err(e) => Some(format!("wall.mode failed {e}")),
                    };
                    if let Some(line) = line {
                        let reply = wall.run(line);
                        log::info!("wall.mode {}: {}", to.as_str(), reply.text);
                    }
                }
                self.redraw();
                return;
            }
            WallEffect::ConfigKnobChanged { key, value } => {
                log::debug!("wall knob {key} is now {value:?}");
                if key == "optionAsAlt" {
                    self.sync_macos_option_as_alt();
                }
                if key == "boldIsBright" {
                    if let (Some(wall), Some(Terminals::Live(sessions))) =
                        (&self.wall, &mut self.terms)
                    {
                        sessions.set_bold_is_bright(wall.config().bold_is_bright);
                    }
                }
                self.sync_font_and_text_knobs(Some(&key));
                self.redraw();
                return;
            }
            other => other,
        };
        let (Some(wall), Some(terms)) = (&mut self.wall, &mut self.terms) else {
            return;
        };
        match effect {
            WallEffect::Redraw => {
                self.redraw();
            }
            WallEffect::SetCursor { cursor } => {
                self.win
                    .set_cursor(self.gfx.as_ref().map(|g| g.window.as_ref()), cursor);
            }
            other => {
                let Terminals::Live(sessions) = terms else {
                    // No terminals to ask (still connecting, or the fixed test pattern): forget
                    // the request so nothing waits for it, and tell the person who asked.
                    let asked = match &other {
                        WallEffect::SpawnTerminal { request, .. }
                        | WallEffect::ReattachTerminal { request, .. } => {
                            wall.cancel_pending_spawn(*request)
                        }
                        WallEffect::AttachTerminal { id, .. } => wall.cancel_pending_spawn_for(id),
                        _ => false,
                    };
                    if asked {
                        wall.notify(match terms {
                            Terminals::Connecting => {
                                "terminals aren't connected yet: try again in a moment"
                            }
                            _ => "the test pattern has no terminals to start",
                        });
                    }
                    return;
                };
                match other {
                    WallEffect::SpawnTerminal {
                        request,
                        argv,
                        cols,
                        rows,
                        ..
                    } => {
                        revive_gone_termd(
                            wall,
                            sessions,
                            &mut self.render_ids,
                            self.gfx.as_mut().map(|g| &mut g.renderer),
                        );
                        match sessions.spawn(
                            argv,
                            cols.min(u32::from(u16::MAX)) as u16,
                            rows.min(u32::from(u16::MAX)) as u16,
                        ) {
                            Ok((id, cols, rows)) => {
                                let mut appeared = TerminalAppeared::new(
                                    id.clone(),
                                    u32::from(cols),
                                    u32::from(rows),
                                )
                                .answering(request);
                                if let Some(state) = sessions.conn_state(&id) {
                                    appeared =
                                        appeared.with_conn_state(super::conn_state_to_wall(state));
                                }
                                if let Some(role) = sessions.role(&id) {
                                    appeared = appeared.with_role(role);
                                }
                                appeared = appeared
                                    .with_owner(sessions.owner(&id).cloned())
                                    .with_last_writer(sessions.last_writer(&id).cloned());
                                wall.terminal_appeared(appeared);
                            }
                            Err(e) => {
                                wall.cancel_pending_spawn(request);
                                log::error!("the wall could not start a terminal: {e}");
                                wall.notify(&format!("could not start a terminal: {e}"));
                            }
                        }
                        self.refresh_termd_status();
                    }
                    WallEffect::ReattachTerminal {
                        request,
                        id,
                        fallback_argv,
                        cols,
                        rows,
                    } => {
                        match sessions.reattach(&id) {
                            Ok((c, r)) => {
                                let mut appeared =
                                    TerminalAppeared::new(id.clone(), u32::from(c), u32::from(r))
                                        .answering(request);
                                if let Some(title) = sessions.default_title_for(&id) {
                                    appeared = appeared.with_title(title);
                                }
                                if let Some(state) = sessions.conn_state(&id) {
                                    appeared =
                                        appeared.with_conn_state(super::conn_state_to_wall(state));
                                }
                                if let Some(role) = sessions.role(&id) {
                                    appeared = appeared.with_role(role);
                                }
                                appeared = appeared
                                    .with_owner(sessions.owner(&id).cloned())
                                    .with_last_writer(sessions.last_writer(&id).cloned());
                                wall.terminal_appeared(appeared);
                            }
                            Err(e) => {
                                log::info!("local reattach of {id} unavailable ({e}); falling back to attach shell wrapper");
                                // Only here: a reattach that works is in the agents' own
                                // namespace and needs no daemon in the wall's.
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
                                        let mut appeared = TerminalAppeared::new(
                                            spawn_id.clone(),
                                            u32::from(c),
                                            u32::from(r),
                                        )
                                        .answering(request);
                                        if let Some(state) = sessions.conn_state(&spawn_id) {
                                            appeared = appeared
                                                .with_conn_state(super::conn_state_to_wall(state));
                                        }
                                        if let Some(role) = sessions.role(&spawn_id) {
                                            appeared = appeared.with_role(role);
                                        }
                                        wall.terminal_appeared(appeared);
                                    }
                                    Err(err) => {
                                        wall.cancel_pending_spawn(request);
                                        log::error!("the wall could not attach terminal: {err}");
                                        wall.notify(&format!("could not start a terminal: {err}"));
                                    }
                                }
                            }
                        }
                        self.refresh_termd_status();
                    }
                    WallEffect::AttachTerminal {
                        id,
                        unlinked_fallback_argv,
                        cols,
                        rows,
                    } => {
                        match sessions.attach_remote(&id) {
                            Ok(term_session::RemoteAttachOutcome::Attached {
                                cols: c,
                                rows: r,
                                conn_state,
                                role,
                            }) => {
                                self.pending_remote_attaches.remove(&id);
                                let mut appeared =
                                    TerminalAppeared::new(id.clone(), u32::from(c), u32::from(r))
                                        .with_conn_state(super::conn_state_to_wall(&conn_state))
                                        .with_role(role);
                                if let Some(title) = sessions.default_title_for(&id) {
                                    appeared = appeared.with_title(title);
                                }
                                appeared = appeared
                                    .with_owner(sessions.owner(&id).cloned())
                                    .with_last_writer(sessions.last_writer(&id).cloned());
                                wall.terminal_appeared(appeared);
                            }
                            Ok(term_session::RemoteAttachOutcome::Pending) => {
                                self.pending_remote_attaches.insert(
                                    id,
                                    PendingRemoteFallback {
                                        unlinked_fallback_argv,
                                        cols,
                                        rows,
                                    },
                                );
                            }
                            Err(err) if err.allows_unlinked_fallback() => {
                                self.pending_remote_attaches.remove(&id);
                                if let Some(fallback_argv) = unlinked_fallback_argv {
                                    log::info!(
                                        "remote stream attach of {id} unavailable ({err}); falling back to unlinked attach shell"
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
                                            wall.rekey_pending_spawn(&id, &spawn_id);
                                            let mut appeared = TerminalAppeared::new(
                                                spawn_id.clone(),
                                                u32::from(c),
                                                u32::from(r),
                                            );
                                            if let Some(state) = sessions.conn_state(&spawn_id) {
                                                appeared = appeared.with_conn_state(
                                                    super::conn_state_to_wall(state),
                                                );
                                            }
                                            if let Some(role) = sessions.role(&spawn_id) {
                                                appeared = appeared.with_role(role);
                                            }
                                            wall.terminal_appeared(appeared);
                                        }
                                        Err(spawn_err) => {
                                            wall.cancel_pending_spawn_for(&id);
                                            log::error!(
                                                "the wall could not attach terminal {id}: {spawn_err}"
                                            );
                                            wall.notify(&format!(
                                                "could not attach {id}: {spawn_err}"
                                            ));
                                        }
                                    }
                                } else {
                                    wall.cancel_pending_spawn_for(&id);
                                    log::warn!("could not attach remote terminal {id}: {err}");
                                    wall.notify(&format!("could not attach {id}: {err}"));
                                }
                            }
                            Err(err) => {
                                self.pending_remote_attaches.remove(&id);
                                wall.cancel_pending_spawn_for(&id);
                                log::warn!("could not attach remote terminal {id}: {err}");
                                wall.notify(&format!("could not attach {id}: {err}"));
                            }
                        }
                        self.refresh_termd_status();
                    }
                    WallEffect::KillTerminal { id } => {
                        self.pending_remote_attaches.remove(&id);
                        sessions.kill(&id);
                        self.refresh_termd_status();
                    }
                    WallEffect::DismissTerminal { id } => {
                        self.pending_remote_attaches.remove(&id);
                        sessions.dismiss(&id);
                        self.render_ids
                            .remove_from(&id, self.gfx.as_mut().map(|g| &mut g.renderer));
                        self.refresh_termd_status();
                    }
                    WallEffect::RetryTerminal { id } => {
                        self.bus_stream_unavailable_notified = false;
                        sessions.retry_terminal(&id);
                    }
                    WallEffect::ResizeTerminal {
                        id,
                        cols,
                        rows,
                        take,
                    } => sessions.resize_with_take(
                        &id,
                        cols.min(u32::from(u16::MAX)) as u16,
                        rows.min(u32::from(u16::MAX)) as u16,
                        take,
                    ),
                    WallEffect::TakeTerminal {
                        id,
                        cols,
                        rows,
                        if_vacant,
                        transient,
                    } => {
                        sessions.take(
                            &id,
                            term_session::TakeOptions {
                                size: Some((
                                    cols.min(u32::from(u16::MAX)) as u16,
                                    rows.min(u32::from(u16::MAX)) as u16,
                                )),
                                if_vacant,
                                transient,
                                lease: None,
                                recall: false,
                            },
                        );
                    }
                    WallEffect::ReleaseTerminal { id } => {
                        sessions.release(&id, None);
                    }
                    WallEffect::SetViewport { id, cols, rows } => {
                        sessions.viewport(
                            &id,
                            cols.min(u32::from(u16::MAX)) as u16,
                            rows.min(u32::from(u16::MAX)) as u16,
                        );
                    }
                    WallEffect::SendKey { id, key } => {
                        if key.action != wall_core::keymap::TerminalKeyAction::Release {
                            if let Some(screen) = sessions.screen(&id) {
                                self.latency
                                    .key_sent(&id, screen.generation, Instant::now());
                            }
                        }
                        sessions.key(&id, &super::wall_key_to_term(&key));
                    }
                    WallEffect::PasteTerminal { id, text } => sessions.paste(&id, &text),
                    WallEffect::SendMouse { id, event } => {
                        sessions.mouse(&id, &super::wall_mouse_to_term(&event))
                    }
                    // wall-core emits +lines for up-into-history; Sessions::scroll takes negative for up.
                    WallEffect::ScrollTerminal { id, lines, cell } => {
                        sessions.scroll(&id, lines.saturating_neg(), cell.x, cell.y)
                    }
                    WallEffect::ScrollTerminalLive { id } => sessions.scroll_live(&id),
                    WallEffect::RefreshTerminal { id } => sessions.repaint(&id),
                    _ => {}
                }
            }
        }
        self.sync_panel_visibility();
    }
}
