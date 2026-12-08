//! Control-socket verbs (`wallctl`, `app.*`) and `wall.import`.

use std::path::PathBuf;

use wall_core::geom::Point;
use wall_core::input::Platform;
use wall_core::layout::Size;
use wall_core::model::CellGeometry;
use wall_core::wall::{screen_lookup, TerminalAppeared, Wall, WallOptions as RulesOptions};
use winit::dpi::PhysicalPosition;
use winit::event::{MouseScrollDelta, TouchPhase};

#[cfg(feature = "egui-ui")]
use super::pointer::pointer_target;
#[cfg(feature = "egui-ui")]
use super::pointer::PointerTarget;
use super::{epoch_now_ms, lifecycle::store_dir};
use super::{screen_text, wall_panel_pad, App, Terminals};

impl App {
    /// Run the verb lines `wallctl` sent, and answer each.
    pub(super) fn serve_control(&mut self) {
        if self.control.is_none() {
            return;
        }
        let mut ran = false;
        while let Some(request) = self
            .control
            .as_ref()
            .and_then(wall_control::Server::try_recv)
        {
            let (line, responder) = request.into_parts();
            // A command can change what a panel shows; moving the camera, or
            // only reading, cannot.
            if !matches!(
                line.split_whitespace().next(),
                Some(
                    "app.wheel"
                        | "app.wheel_seq"
                        | "app.move"
                        | "app.pinch"
                        | "app.live_wheel"
                        | "app.live_pinch"
                        | "app.live_move"
                        | "app.latency"
                        | "app.perf"
                        | "app.where"
                        | "app.text"
                        | "app.trace"
                )
            ) {
                self.ui_epoch += 1;
            }
            // The window's own few verbs: what a script needs that the wall's
            // rules cannot give (pixels, a terminal's text, quitting).
            let argv = match wall_core::router::CommandRouter::<()>::parse_line(&line) {
                Ok(argv) => argv,
                Err(err) => {
                    let first = line
                        .split_whitespace()
                        .next()
                        .unwrap_or("")
                        .trim_matches('"');
                    if first.starts_with("app.") || matches!(first, "wall.import" | "wall.hud") {
                        responder.send(format!("ERR: {err}"));
                        continue;
                    }
                    Vec::new()
                }
            };
            match argv.first().map(String::as_str) {
                // Live event-loop gesture injection for FPS benchmarking: drives the
                // exact OS trackpad/pointer path (`wheel`/`pinch`/`move_cursor` + `redraw`)
                // without synchronous offscreen `draw(false)` passes.
                Some("app.live_wheel") => {
                    let parsed = (
                        argv.get(1).and_then(|s| s.parse::<f64>().ok()),
                        argv.get(2).and_then(|s| s.parse::<f64>().ok()),
                        argv.get(3).and_then(|s| s.parse::<f64>().ok()),
                        argv.get(4).and_then(|s| s.parse::<f64>().ok()),
                    );
                    if let (Some(x), Some(y), Some(dx), Some(dy)) = parsed {
                        self.cursor = Point::new(x, y);
                        let sf = self.scale_factor();
                        self.wheel(
                            MouseScrollDelta::PixelDelta(PhysicalPosition::new(dx * sf, dy * sf)),
                            TouchPhase::Moved,
                        );
                        responder.send("OK");
                    } else {
                        responder.send("ERR: usage: app.live_wheel <x> <y> <dx> <dy>");
                    }
                    continue;
                }
                Some("app.live_pinch") => {
                    let parsed = (
                        argv.get(1).and_then(|s| s.parse::<f64>().ok()),
                        argv.get(2).and_then(|s| s.parse::<f64>().ok()),
                        argv.get(3).and_then(|s| s.parse::<f64>().ok()),
                    );
                    if let (Some(x), Some(y), Some(factor)) = parsed {
                        self.cursor = Point::new(x, y);
                        self.pinch(factor - 1.0, TouchPhase::Moved);
                        responder.send("OK");
                    } else {
                        responder.send("ERR: usage: app.live_pinch <x> <y> <factor>");
                    }
                    continue;
                }
                Some("app.live_move") => {
                    let parsed = (
                        argv.get(1).and_then(|s| s.parse::<f64>().ok()),
                        argv.get(2).and_then(|s| s.parse::<f64>().ok()),
                    );
                    if let (Some(x), Some(y)) = parsed {
                        let sf = self.scale_factor();
                        let pos = PhysicalPosition::new(x * sf, y * sf);
                        #[cfg(feature = "egui-ui")]
                        let ui_pointer = {
                            let over = self.buttons == 0
                                && self.gfx.as_ref().and_then(|g| g.ui.as_ref()).is_some_and(
                                    |ui| {
                                        pointer_target(
                                            ui.is_active(),
                                            ui.context(),
                                            Point::new(x, y),
                                            self.buttons,
                                        ) == PointerTarget::Ui
                                    },
                                );
                            if self.buttons == 0 {
                                if let Some(g) = &mut self.gfx {
                                    g.ensure_ui(&self.ctx.device)
                                        .push_script_pointer_moved(egui::pos2(x as f32, y as f32));
                                }
                            }
                            if over || self.was_over_ui {
                                self.redraw();
                            }
                            self.was_over_ui = over;
                            over
                        };
                        #[cfg(not(feature = "egui-ui"))]
                        let ui_pointer = false;
                        let _ = pos;
                        if !ui_pointer {
                            self.move_cursor(x, y);
                        } else {
                            self.cursor = Point::new(x, y);
                        }
                        responder.send("OK");
                    } else {
                        responder.send("ERR: usage: app.live_move <x> <y>");
                    }
                    continue;
                }
                Some("app.shot") => {
                    match argv.get(1) {
                        Some(path) if argv.len() == 2 => {
                            self.pending_shot = Some((PathBuf::from(path), responder))
                        }
                        _ => {
                            responder.send("ERR: usage: app.shot <path.png>");
                        }
                    }
                    ran = true;
                    continue;
                }
                Some("app.trace") => {
                    // What each terminal's session saw and published, for a flash only a
                    // person's own session shows (`term_session::trace`).
                    let reply = match argv.get(1).map(String::as_str) {
                        Some("off") if argv.len() == 2 => {
                            term_session::trace::set_dir(None);
                            "OK: trace off".to_string()
                        }
                        Some(dir) if argv.len() == 2 => match std::fs::create_dir_all(dir) {
                            Ok(()) => {
                                term_session::trace::set_dir(Some(PathBuf::from(dir)));
                                format!("OK: tracing every terminal into {dir}/<id>.trace")
                            }
                            Err(e) => format!("ERR: {dir}: {e}"),
                        },
                        _ => "ERR: usage: app.trace <dir> | off".to_string(),
                    };
                    responder.send(reply);
                    continue;
                }
                Some("app.text") => {
                    let reply = match (argv.get(1), &self.terms) {
                        (Some(id), Some(terms)) if argv.len() == 2 => match terms.screen(id) {
                            Some(s) => screen_text(s),
                            None => format!("ERR: no terminal '{id}'"),
                        },
                        _ => "ERR: usage: app.text <terminal id>".to_string(),
                    };
                    responder.send(reply);
                    continue;
                }
                Some("app.perf") => {
                    let reset = match argv.get(1).map(String::as_str) {
                        None => false,
                        Some("reset") if argv.len() == 2 => true,
                        _ => {
                            responder.send("ERR: usage: app.perf [reset]");
                            continue;
                        }
                    };
                    responder.send(self.perf.control_summary(reset));
                    continue;
                }
                Some("app.state") => {
                    let reply = match &self.wall {
                        Some(wall) => {
                            let snap = wall.model().snapshot();
                            let notice =
                                snap.notice.or_else(|| wall.status_notice().map(|n| n.text));
                            let terms_desc: Vec<_> = snap
                                .terminals
                                .iter()
                                .map(|t| {
                                    let pos =
                                        wall.model().terminal(&t.id).map_or((0.0, 0.0), |e| {
                                            (
                                                (e.position.x * 10.0).round() / 10.0,
                                                (e.position.y * 10.0).round() / 10.0,
                                            )
                                        });
                                    (
                                        t.id.clone(),
                                        t.name.clone(),
                                        pos,
                                        (t.cols, t.rows),
                                        t.generation,
                                    )
                                })
                                .collect();
                            format!(
                                "connected={} focused={:?} notice={:?} terminals={:?}",
                                snap.connected, snap.focused_id, notice, terms_desc
                            )
                        }
                        None => "ERR: the wall is not open yet".to_string(),
                    };
                    responder.send(reply);
                    continue;
                }
                Some("app.probe") => {
                    let reason = match argv.get(1).map(String::as_str) {
                        None => None,
                        Some("wake") if argv.len() == 2 => Some("wake"),
                        Some("network") if argv.len() == 2 => Some("network"),
                        _ => {
                            responder.send("ERR: usage: app.probe [wake|network]");
                            continue;
                        }
                    };
                    let reply = match &self.terms {
                        Some(Terminals::Live(sessions)) => {
                            sessions.probe_with_reason(reason);
                            if let Some(agents) = &mut self.agents {
                                agents.probe_refresh();
                            }
                            ran = true;
                            match reason {
                                Some(r) => format!("OK: probed {r}"),
                                None => "OK: probed".to_string(),
                            }
                        }
                        _ => "ERR: the wall has no live sessions".to_string(),
                    };
                    responder.send(reply);
                    continue;
                }
                Some("app.quit") => {
                    responder.send("OK: quitting");
                    self.quit = true;
                    ran = true;
                    continue;
                }
                Some("app.palette") => {
                    let reply = match &mut self.wall {
                        Some(wall) => {
                            let next = match argv.get(1).map(String::as_str) {
                                Some("open") => true,
                                Some("close") => false,
                                Some("toggle") | None => !wall.palette_open(),
                                Some(other) => {
                                    responder.send(format!(
                                        "ERR: takes toggle|open|close, not '{other}'"
                                    ));
                                    continue;
                                }
                            };
                            wall.set_palette_open(next);
                            format!("OK: palette {}", if next { "open" } else { "closed" })
                        }
                        None => "ERR: the wall is not open yet".to_string(),
                    };
                    responder.send(reply);
                    ran = true;
                    continue;
                }
                #[cfg(feature = "egui-ui")]
                Some("app.hud") => {
                    let next = match argv.get(1).map(String::as_str) {
                        Some("open") => true,
                        Some("close") => false,
                        Some("toggle") | None => !self.hud_open,
                        Some(other) => {
                            responder.send(format!("ERR: takes toggle|open|close, not '{other}'"));
                            continue;
                        }
                    };
                    self.hud_open = next;
                    responder.send(format!("OK: hud {}", if next { "open" } else { "closed" }));
                    ran = true;
                    continue;
                }
                Some("wall.import") => {
                    let reply = self.handle_wall_import(&argv);
                    responder.send(reply);
                    ran = true;
                    continue;
                }
                _ => {}
            }
            if let Some(parsed) = crate::script::parse_script_line(&line) {
                let reply = match parsed {
                    Ok(cmd) => self.run_script(cmd),
                    Err(err) => format!("ERR: {err}"),
                };
                responder.send(reply);
                ran = true;
                continue;
            }
            let now_ms = self.now_ms();
            match (&mut self.wall, &self.terms) {
                (Some(wall), Some(terms)) => {
                    wall.set_now_ms(now_ms);
                    let lookup = screen_lookup(|id| terms.screen(id));
                    match &mut self.agents {
                        Some(agents) => {
                            agents.run_control_verb_with_screens(
                                wall,
                                line.as_str(),
                                &lookup,
                                move |r| {
                                    responder.send(r.text);
                                },
                            );
                            if let Some(msg) = agents.take_notice() {
                                wall.notify(&msg);
                            }
                        }
                        None => {
                            let reply = wall.run_with_screens(line.as_str(), &lookup).text;
                            responder.send(reply);
                        }
                    }
                }
                _ => {
                    responder.send("ERR: the wall is not open yet");
                }
            }
            ran = true;
        }
        if ran {
            self.apply_effects();
            self.draw(false);
            self.redraw();
        }
    }

    /// Import a browser-wall JSON export into this namespace's native [`WallStore`]
    /// and re-adopt live terminals against the imported layout, groups, splits, names,
    /// panels, and config knobs.
    fn handle_wall_import(&mut self, argv: &[String]) -> String {
        if !(2..=3).contains(&argv.len()) {
            return "ERR: usage: wall.import <browser-export.json> [browser-scope]".to_string();
        }
        let Some(ns) = self.persistent_ns.clone() else {
            return "ERR: wall.import requires a namespace-backed wall (not --wall-test-pattern)"
                .to_string();
        };
        let dir = store_dir();
        let export_path = std::path::Path::new(&argv[1]);
        let source_scope = argv.get(2).map(String::as_str);
        let report =
            match wall_core::import::import_browser_file(export_path, source_scope, &dir, &ns) {
                Ok(r) => r,
                Err(msg) => return format!("ERR: {msg}"),
            };
        if let Some(g) = &self.gfx {
            let was_connected = self
                .wall
                .as_ref()
                .is_none_or(|w| w.model().snapshot().connected);
            let metrics = g.renderer.metrics();
            let sf = g.window.scale_factor();
            let mut born_config = wall_core::config::WallConfig::default();
            wall_core::live_config::apply_knobs_to_wall_config(
                &mut born_config,
                &self.runtime_config.knobs,
            );
            let rules = RulesOptions {
                born_config,
                geometry: CellGeometry::with_padding(
                    f64::from(metrics.cell_width * g.cell_scale),
                    f64::from(metrics.cell_height * g.cell_scale),
                    f64::from(wall_panel_pad(self.wall.as_ref())),
                    f64::from(wall_panel_pad(self.wall.as_ref())),
                ),
                platform: Platform::host(),
                viewport: Size::new(
                    f64::from(g.config.width) / sf,
                    f64::from(g.config.height) / sf,
                ),
                scale_factor: sf,
                namespace: ns.clone(),
                ..RulesOptions::default()
            };
            let mut wall = Wall::open(dir, ns.clone(), rules);
            wall.set_history(Box::new(wall_history::LinearHistory::new()));
            if let Some(info) = &self.run_mode_info {
                wall.set_run_mode(info.clone());
            }
            if let Some(Terminals::Live(sessions)) = &self.terms {
                let import_now_ms = epoch_now_ms();
                let welcome = sessions.hub().welcome();
                wall.on_termd_welcome(
                    welcome.instance.as_deref().unwrap_or(""),
                    &welcome.features,
                    import_now_ms,
                );
                let live_ids: Vec<String> = sessions.ids().map(str::to_string).collect();
                let preserve_ids = super::preserved_live_ids(&wall, &live_ids);
                if !preserve_ids.is_empty() {
                    wall.set_live_terminals(&preserve_ids);
                }
                for id in &live_ids {
                    let (cols, rows, title, modes) = sessions.screen(id).map_or(
                        (
                            wall_core::wall::DEFAULT_SPAWN_COLS,
                            wall_core::wall::DEFAULT_SPAWN_ROWS,
                            String::new(),
                            term_cells::Modes::default(),
                        ),
                        |s| {
                            (
                                u32::from(s.cols),
                                u32::from(s.rows),
                                s.title.clone(),
                                s.modes,
                            )
                        },
                    );
                    let mut appeared = TerminalAppeared::adopted(id.clone(), cols, rows)
                        .with_title(title)
                        .with_modes(modes);
                    if let Some(state) = sessions.conn_state(id) {
                        appeared = appeared.with_conn_state(state.clone());
                    }
                    if let Some(role) = sessions.role(id) {
                        appeared = appeared.with_role(super::map_panel_role(role));
                    }
                    appeared = appeared
                        .with_owner(sessions.owner(id).map(super::map_panel_owner))
                        .with_last_writer(sessions.last_writer(id).map(super::map_panel_writer));
                    wall.terminal_appeared(appeared);
                }
                for id in &preserve_ids {
                    if !live_ids.iter().any(|live| live == id) && super::is_local_agent_panel_id(id)
                    {
                        wall.terminal_appeared(super::restored_local_exited_appeared(
                            id,
                            sessions,
                            import_now_ms,
                        ));
                    }
                }
                wall.set_connected(was_connected);
            }
            self.wall = Some(wall);
            if let (Some(wall), Some(Terminals::Live(sessions))) = (&self.wall, &mut self.terms) {
                sessions.set_bold_is_bright(wall.config().bold_is_bright);
            }
            self.sync_font_and_text_knobs(None);
            self.sync_macos_option_as_alt();
            self.apply_effects();
            self.refresh_termd_status();
            if let Some(wall) = &mut self.wall {
                if wall.frame().fullscreen_backdrop.is_none() {
                    wall.run("wall.fit");
                }
            }
        }
        report.summary_text()
    }
}
