//! Drawing a frame: the wall's description into renderer draw lists, the egui
//! panels, and the renderer ids of terminals.

use std::collections::HashMap;
use std::path::PathBuf;
use std::time::Instant;

use glam::Vec2;
use wall_core::geom::Point;
use wall_core::status::TermdState;
#[cfg(feature = "egui-ui")]
use wall_core::wall::screen_lookup;
use wall_core::wall::WallFrame as Described;

#[cfg(feature = "egui-ui")]
use crate::agents_panel::WallAgentsPanel;
use wall_render::camera::WallCamera;
use wall_render::cell::{CellLinkHover, CellSelection};
use wall_render::labels::Label;
use wall_render::renderer::{TerminalDraw, WallFrame, WallRenderer, WallTarget};
use wall_render::shapes::Shape;
#[cfg(feature = "egui-ui")]
use wall_ui::ui::{show_debug_hud, DebugHudInput, HudTerminalInfo, WallUi};

#[cfg(feature = "egui-ui")]
use super::pointer::pointer_target;
#[cfg(feature = "egui-ui")]
use super::pointer::PointerTarget;
use super::{clipboard::hovered_drop_notice, epoch_now_ms};
use super::{App, Terminals};

/// Maps terminal string ids to monotonic `u64` renderer keys so closed terminals can be
/// freed from [`WallRenderer`] without ever colliding ids across spawn/close cycles.
#[derive(Default)]
pub(super) struct RenderIds {
    next: u64,
    ids: HashMap<String, u64>,
}

impl RenderIds {
    fn id_for(&mut self, id: &str) -> u64 {
        if let Some(&existing) = self.ids.get(id) {
            return existing;
        }
        self.next = self.next.saturating_add(1);
        self.ids.insert(id.to_string(), self.next);
        self.next
    }

    /// Forget `id` and free its cached GPU buffers in `renderer`, if present.
    pub(super) fn remove_from(&mut self, id: &str, renderer: Option<&mut WallRenderer>) -> bool {
        let Some(rid) = self.ids.remove(id) else {
            return false;
        };
        renderer.is_some_and(|r| r.remove_terminal(rid))
    }

    /// Keep only `live_ids`, freeing cached GPU buffers for terminals absent after reconnect.
    pub(super) fn retain_live(&mut self, live_ids: &[String], renderer: Option<&mut WallRenderer>) {
        self.ids
            .retain(|id, _| live_ids.iter().any(|live| live == id));
        if let Some(r) = renderer {
            r.retain_terminals(|rid| self.ids.values().any(|&live_rid| live_rid == rid));
        }
    }
}

fn parse_css_hex(s: &str) -> Option<u32> {
    let h = s.trim().trim_start_matches('#');
    let full = match h.len() {
        3 => h.chars().flat_map(|c| [c, c]).collect::<String>(),
        6 => h.to_string(),
        _ => return None,
    };
    u32::from_str_radix(&full, 16).ok()
}

/// `#rrggbb` (or `#rgb`) as packed opaque sRGB RGBA8; anything else is magenta.
fn css_rgb_u32(s: &str) -> u32 {
    let v = parse_css_hex(s).unwrap_or(0xff00ff);
    term_cells::rgb(
        ((v >> 16) & 0xff) as u8,
        ((v >> 8) & 0xff) as u8,
        (v & 0xff) as u8,
    )
}

fn v2(p: Point) -> Vec2 {
    Vec2::new(p.x as f32, p.y as f32)
}

/// Whether two wall frames show the exact same `egui` panel chrome, ignoring
/// canvas-only churn (`graph_edges`, `message_flights`, `animating`,
/// `paper`, `map_labels`, `drop_preview`, and `camera` when `!camera_matters`).
#[cfg(feature = "egui-ui")]
fn ui_frame_matches(
    a: &Described,
    b: &Described,
    camera_matters: bool,
    canvas_moving: bool,
) -> bool {
    if a.viewport != b.viewport
        || a.scale_factor != b.scale_factor
        || a.corner_radius != b.corner_radius
        || a.panels != b.panels
        || a.menu != b.menu
        || a.palette_open != b.palette_open
        || a.notice != b.notice
        || a.status_notice != b.status_notice
        || a.fullscreen_backdrop != b.fullscreen_backdrop
        || a.selection_outlines != b.selection_outlines
        || a.lasso.is_some() != b.lasso.is_some()
    {
        return false;
    }
    if camera_matters {
        a.camera == b.camera && a.title_bars == b.title_bars && a.terminals == b.terminals
    } else {
        a.terminals.len() == b.terminals.len()
            && a.terminals.iter().zip(&b.terminals).all(|(x, y)| {
                x.id == y.id
                    && x.focused == y.focused
                    && x.close_hold_progress == y.close_hold_progress
                    && x.conn_state == y.conn_state
            })
            && a.title_bars.len() == b.title_bars.len()
            && a.title_bars.iter().zip(&b.title_bars).all(|(x, y)| {
                x.terminal_id == y.terminal_id
                    && x.conn_state == y.conn_state
                    && (canvas_moving || x.hovered == y.hovered)
            })
    }
}

impl App {
    fn render_id(&mut self, id: &str) -> u64 {
        self.render_ids.id_for(id)
    }

    /// The wall's description of a frame as the renderer's draw lists.
    #[expect(
        clippy::too_many_lines,
        reason = "one arm per kind of thing the wall describes; splitting it scatters the mapping"
    )]
    pub(super) fn draw(&mut self, to_surface: bool) {
        self.wakes
            .redraw_armed
            .store(false, std::sync::atomic::Ordering::SeqCst);
        self.key_echo_at = None;

        // Acquire the swapchain drawable BEFORE pumping sessions, ticking animations,
        // and building the frame so any vsync wait happens first and the drawn frame
        // reflects the freshest possible keystrokes, terminal output, and camera deltas.
        use wgpu::CurrentSurfaceTexture as Cst;
        let t_acq = Instant::now();
        let mut need_reconfigure_redraw = false;
        let frame = if to_surface && !self.win.is_minimized_or_zero() {
            let Some(g) = &mut self.gfx else { return };
            let _s =
                (self.frames == 0).then(|| wall_render::startup::span("first_surface_acquire"));
            match g.surface.get_current_texture() {
                Cst::Success(f) | Cst::Suboptimal(f) => {
                    self.occluded = false;
                    Some(f)
                }
                Cst::Lost | Cst::Outdated => {
                    g.surface.configure(&self.ctx.device, &g.config);
                    need_reconfigure_redraw = true;
                    None
                }
                // Covered or asleep: skip surface present, unless an offscreen shot is waiting.
                Cst::Occluded | Cst::Timeout => {
                    self.occluded = true;
                    None
                }
                Cst::Validation => {
                    log::error!("the wall's surface failed validation; skipping the frame");
                    None
                }
            }
        } else {
            None
        };
        let t_post_acq = Instant::now();
        if need_reconfigure_redraw {
            self.redraw();
            return;
        }

        self.pump(false);
        let now = Instant::now();
        let dt = now
            .duration_since(self.last_tick)
            .as_secs_f64()
            .min(1.0 / 30.0);
        self.last_tick = now;
        self.latency.frame_started(now);
        let now_ms = self.now_ms();
        let Some(wall) = &mut self.wall else { return };
        let moving = wall.tick(dt, now_ms);
        if matches!(
            wall.termd().state(),
            TermdState::Restarting | TermdState::Unreachable
        ) && matches!(&self.terms, Some(Terminals::Live(s)) if s.is_reconnect_socket_absent())
        {
            wall.on_termd_socket_absent(epoch_now_ms());
        }
        let mut described: Described = wall.frame();
        let t_framed = Instant::now();
        let termd_state = wall.termd().state();
        self.animating = moving || described.animating;
        self.termd_tick_at = match termd_state {
            TermdState::Unreachable => Some(Instant::now() + std::time::Duration::from_secs(1)),
            _ => None,
        };
        self.apply_effects();
        if described.notice.is_none() {
            described.notice = hovered_drop_notice(&self.hovered_files);
        }
        let ids: Vec<(String, u64)> = described
            .terminals
            .iter()
            .map(|t| (t.id.clone(), self.render_id(&t.id)))
            .collect();
        let ime_preedit = self.active_ime_preedit().map(str::to_owned);
        #[cfg(feature = "egui-ui")]
        let ime_in_panel = self
            .wall
            .as_ref()
            .is_some_and(|w| self.panels.wants_keyboard(w));
        #[cfg(not(feature = "egui-ui"))]
        let ime_in_panel = false;
        let t_prepped = Instant::now();

        let (Some(g), Some(terms)) = (&mut self.gfx, &self.terms) else {
            return;
        };
        let need_offscreen = self.pending_shot.is_some()
            || self.perf.is_enabled()
            || (self.exit_after == Some(self.frames + 1)
                && std::env::var_os("GLYPH_WALL_SHOT").is_some());
        #[cfg(feature = "egui-ui")]
        let need_ui = (!to_surface && self.exit_after.is_none())
            || g.ui.as_ref().is_some_and(WallUi::has_pending_input)
            || self.ui_repaint_at.is_some_and(|d| now >= d);
        #[cfg(not(feature = "egui-ui"))]
        let need_ui = false;
        if frame.is_none() && !need_offscreen && !need_ui {
            if !to_surface && self.exit_after.is_some() {
                self.frames += 1;
                self.scripted();
            }
            return;
        }
        let sf = self.win.scale_factor() as f32;
        // The wall's camera is in logical pixels per world unit; the
        // renderer's is in physical ones.
        let camera = WallCamera::new(
            Vec2::new(described.camera.x as f32, described.camera.y as f32),
            described.camera.zoom as f32 * sf,
        );
        let viewport = (g.config.width, g.config.height);

        let mut draws: Vec<TerminalDraw<'_>> = Vec::with_capacity(described.terminals.len());
        // A body under a title bar keeps its top corners square; the bar rounds them.
        let barred: std::collections::HashSet<&str> = described
            .title_bars
            .iter()
            .filter(|b| b.rect.height() > 0.0)
            .map(|b| b.terminal_id.as_str())
            .collect();
        g.renderer.style_mut().panel_corner_radius_px =
            (described.corner_radius * f64::from(sf)) as f32;
        for (t, (_, render_id)) in described.terminals.iter().zip(&ids) {
            // Non-`Live` panels (`Reconnecting`, `Lost`, `Ended`) render as cleared state overlays
            // or `[exited]` cards in `describe_frame_chrome_full` — never draw stale terminal cells
            // or cursors behind them.
            if !t.conn_state.is_live() {
                continue;
            }
            let Some(screen) = terms.screen(&t.id) else {
                continue;
            };
            let (focused, border_color) = self.win.terminal_draw_focus(t.focused, t.hovered);
            draws.push(TerminalDraw {
                id: *render_id,
                screen,
                position: v2(t.cell_origin),
                z: t.z as f32,
                scale: g.cell_scale * t.render_scale() as f32,
                focused,
                panel_opacity: None,
                border_color,
                selection: t.text_selection.as_ref().map(|sel| {
                    let fg = (!sel.foreground.trim().eq_ignore_ascii_case("keep"))
                        .then(|| css_rgb_u32(&sel.foreground));
                    CellSelection {
                        start_row: sel.r0.min(usize::from(u16::MAX)) as u16,
                        start_col: sel.c0.min(usize::from(u16::MAX)) as u16,
                        end_row: sel.r1.min(usize::from(u16::MAX)) as u16,
                        end_col: sel.c1.min(usize::from(u16::MAX)) as u16,
                        block: sel.block,
                        background: css_rgb_u32(&sel.background),
                        foreground: fg,
                    }
                }),
                hover_link: t.hovered_link.as_ref().map(|link| {
                    CellLinkHover::new(
                        link.start_row.min(usize::from(u16::MAX)) as u16,
                        link.start_col.min(usize::from(u16::MAX)) as u16,
                        link.end_row.min(usize::from(u16::MAX)) as u16,
                        link.end_col.min(usize::from(u16::MAX)) as u16,
                    )
                }),
                square_top: barred.contains(t.id.as_str()),
                frame_size: Some(Vec2::new(
                    t.body_rect.width() as f32,
                    t.body_rect.height() as f32,
                )),
                frame_pad_scale: t.is_letterboxed().then_some(g.cell_scale * t.scale as f32),
            });
        }

        let mut shapes: Vec<Shape> = Vec::new();
        let mut labels: Vec<Label<'static>> = Vec::new();
        let mut pill_hits: Vec<wall_render::describe::ScrollbackPillHit> = Vec::new();
        let mut conn_action_hits: Vec<wall_render::describe::ConnActionHit> = Vec::new();
        if described.notice.is_none() {
            described.notice = self
                .starting_termd
                .then(|| "starting termd...".to_string())
                .or_else(|| g.renderer.shader_error_notice().map(str::to_owned));
        }
        let paper = {
            let metrics = g.renderer.metrics();
            let family = g.renderer.font_family();
            let mut fonts = wall_render::chrome::ChromeFonts::new(
                metrics,
                g.renderer.glyphs_mut().atlas_mut(),
                family,
            );
            let hovered_conn = self
                .hovered_conn_action
                .as_ref()
                .map(|(id, kind)| (id.as_str(), *kind));
            let paper = wall_render::describe::describe_frame_chrome_full(
                &described,
                &camera,
                viewport,
                sf,
                &mut fonts,
                &mut shapes,
                &mut labels,
                |id| terms.scrollback(id),
                self.hovered_scrollback_pill.as_deref(),
                &mut pill_hits,
                hovered_conn,
                &mut conn_action_hits,
                Some(&crate::os_events::format_local_hhmm),
                !cfg!(feature = "egui-ui"),
            );
            if !ime_in_panel {
                if let Some(preedit_text) = ime_preedit.as_deref() {
                    if let Some(focused) = ime_preedit_target(&described) {
                        if let Some(screen) = terms.screen(&focused.id) {
                            let (cursor_top_left, cell_size) = ime_preedit_geometry(
                                focused,
                                screen.cursor.col,
                                screen.cursor.row,
                                g.cell_scale,
                                metrics.cell_width,
                                metrics.cell_height,
                            );
                            let body_rect = wall_render::metrics::WorldRect::new(
                                Vec2::new(
                                    focused.body_rect.min_x as f32,
                                    focused.body_rect.min_y as f32,
                                ),
                                Vec2::new(
                                    focused.body_rect.max_x as f32,
                                    focused.body_rect.max_y as f32,
                                ),
                            );
                            wall_render::chrome::push_ime_preedit(
                                &mut shapes,
                                &mut labels,
                                &mut fonts,
                                wall_render::chrome::ChromeView::new(camera.zoom, sf),
                                &wall_render::chrome::ImePreeditDesc {
                                    text: preedit_text,
                                    cursor_top_left,
                                    cell_size,
                                    body_rect,
                                    z: focused.z as f32 + 0.05,
                                },
                            );
                        }
                    }
                }
            }
            paper
        };
        if let Some(ref hid) = self.hovered_scrollback_pill {
            if !pill_hits.iter().any(|p| p.terminal_id == *hid) {
                self.hovered_scrollback_pill = None;
            }
        }
        self.scrollback_pills = pill_hits;
        if let Some((ref hid, hkind)) = self.hovered_conn_action {
            if !conn_action_hits
                .iter()
                .any(|h| h.terminal_id == *hid && h.kind == hkind)
            {
                self.hovered_conn_action = None;
            }
        }
        self.conn_actions = conn_action_hits;
        let t_chromed = Instant::now();
        let wall_frame = WallFrame {
            paper: Some(&paper),
            terminals: &draws,
            shapes: &shapes,
            labels: &labels,
        };
        self.blink_repaint_at = g.renderer.next_cursor_blink(&draws, Instant::now());
        let view = frame
            .as_ref()
            .map(|f| f.texture.create_view(&Default::default()))
            .or_else(|| {
                self.perf.occluded_view(
                    &self.ctx.device,
                    g.config.format,
                    g.config.width,
                    g.config.height,
                )
            });
        let mut encoder = view.as_ref().map(|_| {
            self.ctx
                .device
                .create_command_encoder(&wgpu::CommandEncoderDescriptor {
                    label: Some("wall frame"),
                })
        });
        // Prepare wall GPU buffers before running UI so `DebugHudInput` sees this frame's
        // upload stats, then encode any offscreen egui pass FIRST so the main swapchain pass
        // can composite the UI in a single pass with zero `LoadOp::Load` and discarded depth.
        let stats = if view.is_some() {
            g.renderer.prepare(
                &self.ctx.device,
                &self.ctx.queue,
                viewport,
                &camera,
                &wall_frame,
            )
        } else {
            wall_render::renderer::UploadStats::default()
        };

        let camera_gesture_active = self.camera_gesture_until.is_some_and(|t| now < t);
        if !camera_gesture_active {
            self.camera_gesture_until = None;
        }
        #[cfg(feature = "egui-ui")]
        let canvas_moving = self.buttons != 0 || described.animating || camera_gesture_active;
        #[cfg(feature = "egui-ui")]
        self.panels.set_wall_dragging(canvas_moving);
        let t_prepared = Instant::now();
        #[cfg(feature = "egui-ui")]
        let mut panel_verbs: Vec<String> = Vec::new();
        #[cfg(feature = "egui-ui")]
        let mut agent_verbs: Vec<String> = Vec::new();
        #[cfg(feature = "egui-ui")]
        let mut panel_egui_keys = false;
        #[cfg(feature = "egui-ui")]
        let agents_open = self
            .wall
            .as_ref()
            .zip(self.agents.as_ref())
            .is_some_and(|(w, a)| a.has_open_views(w));
        #[cfg(feature = "egui-ui")]
        let mut ui_painted_on_gpu = false;
        #[cfg(feature = "egui-ui")]
        let mut paint_ui_in_pass = false;
        #[cfg(feature = "egui-ui")]
        let mut ui_painted = {
            let skip_bootstrap_ui = self.frames == 0
                && to_surface
                && self.exit_after.is_none()
                && self.pending_shot.is_none();
            let ui_needed = !skip_bootstrap_ui
                && (self.hud_open
                    || agents_open
                    || self
                        .wall
                        .as_ref()
                        .is_some_and(|w| self.panels.any_open(w, &described))
                    || g.ui.as_ref().is_some_and(WallUi::is_active)
                    || g.ui.as_ref().is_some_and(WallUi::has_pending_input));
            // Reuse the cached offscreen egui texture whenever nothing any panel
            // displays has changed: panning/zooming (when no panel tracks the
            // camera), messages in flight along graph edges, streaming terminal output, and typing
            // into terminals all skip `ctx.run_ui`, tessellation, and buffer
            // uploads, compositing only the active panel rects inside the main pass.
            let over_ui = g.ui.as_ref().is_some_and(|ui| {
                ui.context().dragged_id().is_some()
                    || (self.buttons == 0
                        && pointer_target(ui.is_active(), ui.context(), self.cursor, self.buttons)
                            == PointerTarget::Ui)
            });
            let generation = self.wall.as_ref().map_or(0, |w| w.model().generation());
            let palette_open = described.palette_open || self.panels.palette_open();
            let preview_gen = if palette_open {
                self.wall
                    .as_ref()
                    .map_or(0, |w| w.model().preview_generation())
            } else {
                0
            };
            let camera_matters = agents_open || self.panels.follows_camera(&described);
            let same_inputs =
                self.ui_kept_for
                    .as_ref()
                    .is_some_and(|(gen, pgen, epoch, moving, kept)| {
                        *gen == generation
                            && *pgen == preview_gen
                            && *epoch == self.ui_epoch
                            && *moving == canvas_moving
                            && ui_frame_matches(kept, &described, camera_matters, canvas_moving)
                    });
            let reused = if ui_needed
                && same_inputs
                && !self.hud_open
                && !self.panels.holding()
                && self.ui_rerun_at.is_none_or(|at| Instant::now() < at)
                && self.ui_repaint_at.is_none_or(|at| now < at)
                && !g.ui.as_mut().is_some_and(|ui| ui.input_needs_run(over_ui))
            {
                g.ui.as_ref().and_then(|ui| ui.reuse_ready(viewport))
            } else {
                None
            };
            self.latency.ui(reused.is_some());
            if let Some((wants_keyboard, _wants_pointer)) = reused {
                let _ = g.ensure_ui(&self.ctx.device);
                panel_egui_keys = wants_keyboard;
                if encoder.is_some() {
                    paint_ui_in_pass = true;
                    ui_painted_on_gpu = true;
                }
                None
            } else if ui_needed {
                let hud_terms: Vec<HudTerminalInfo<'_>> = described
                    .terminals
                    .iter()
                    .zip(&ids)
                    .filter_map(|(t, (_, render_id))| {
                        let s = terms.screen(&t.id)?;
                        Some(HudTerminalInfo {
                            id: *render_id,
                            title: &t.id,
                            cols: s.cols,
                            rows: s.rows,
                            scale: t.scale as f32,
                            focused: t.focused,
                        })
                    })
                    .collect();
                let hud_input = DebugHudInput {
                    camera_zoom: camera.zoom,
                    camera_center: camera.center,
                    viewport,
                    stats,
                    terminals: &hud_terms,
                };
                let hud_open = &mut self.hud_open;
                let panels = &mut self.panels;
                let wall_ref = self.wall.as_ref();
                let mut agents_ref = self.agents.as_mut();
                let agent_panel_state = &mut self.agent_panel_state;
                let window_sf = self.win.scale_factor();
                let window_arc = g.window.clone();
                let ui = g.ensure_ui(&self.ctx.device);
                ui.set_corner_radius(described.corner_radius);
                let mut ui_frame = ui.run(&window_arc, viewport, |ctx| {
                    agent_verbs.clear();
                    if let (Some(w), Some(ag)) = (wall_ref, agents_ref.as_deref_mut()) {
                        ag.show_panel(
                            ctx,
                            agent_panel_state,
                            w,
                            viewport,
                            window_sf,
                            &mut agent_verbs,
                        );
                    }
                    if let Some(w) = wall_ref {
                        panel_verbs = panels.show(ctx, w, &described);
                    }
                    if *hud_open {
                        show_debug_hud(ctx, hud_open, &hud_input);
                    }
                });
                panel_egui_keys = ui_frame.wants_keyboard;
                if let (Some(painted), Some(enc)) = (ui_frame.painted.as_mut(), &mut encoder) {
                    if ui.prepare_offscreen(&self.ctx.device, &self.ctx.queue, enc, painted) {
                        paint_ui_in_pass = true;
                    }
                    ui_painted_on_gpu = true;
                }
                if ui_painted_on_gpu {
                    self.ui_kept_for = Some((
                        generation,
                        preview_gen,
                        self.ui_epoch,
                        canvas_moving,
                        Box::new(described.clone()),
                    ));
                } else {
                    self.ui_kept_for = None;
                }
                let after_ui = Instant::now();
                self.ui_rerun_at = ui_frame.repaint_after.map(|d| after_ui + d);
                match ui_frame.repaint_after {
                    Some(delay) if delay.is_zero() => {
                        self.ui_repaint_at = Some(after_ui + std::time::Duration::from_millis(16));
                        if !self.occluded {
                            self.wakes
                                .redraw_armed
                                .store(true, std::sync::atomic::Ordering::SeqCst);
                        }
                        g.window.request_redraw();
                    }
                    Some(delay) => self.ui_repaint_at = Some(after_ui + delay),
                    None => self.ui_repaint_at = None,
                }
                if !ui_frame.wants_pointer {
                    self.win.restore_cursor(&g.window);
                }
                ui_frame.painted
            } else {
                self.ui_repaint_at = None;
                self.ui_kept_for = None;
                if let Some(ui) = g.ui.as_mut() {
                    ui.clear_offscreen();
                }
                None
            }
        };
        let t_ui = Instant::now();
        // Record the wall scene AND cached UI composite into ONE single swapchain pass
        // (zero `LoadOp::Load`, depth discarded at pass end).
        if let (Some(v), Some(enc)) = (&view, &mut encoder) {
            let target = WallTarget {
                color_view: v,
                depth_view: &g.depth,
                width: g.config.width,
                height: g.config.height,
            };
            let ui_ref = {
                #[cfg(feature = "egui-ui")]
                {
                    if paint_ui_in_pass {
                        g.ui.as_ref()
                    } else {
                        None
                    }
                }
                #[cfg(not(feature = "egui-ui"))]
                {
                    None::<&()>
                }
            };
            g.renderer
                .record_prepared_with_overlay(enc, &target, &wall_frame, |pass| {
                    #[cfg(feature = "egui-ui")]
                    if let Some(ui) = ui_ref {
                        ui.record_composite_into_pass(pass);
                    }
                    #[cfg(not(feature = "egui-ui"))]
                    let _ = (pass, ui_ref);
                });
        }
        let t_encoded = Instant::now();
        if let Some(enc) = encoder {
            let presented = frame.is_some();
            let t_submitted =
                self.perf
                    .submit_and_record(&self.ctx, enc, frame, (now, t_acq, t_post_acq), stats);
            let t_end = Instant::now();
            self.latency.frame_done(t_end, presented);
            let ms = |a: Instant, b: Instant| b.saturating_duration_since(a).as_secs_f32() * 1e3;
            self.latency.phases_ms([
                ms(now, t_framed),
                ms(t_framed, t_prepped),
                ms(t_acq, t_post_acq),
                ms(t_prepped, t_chromed),
                ms(t_chromed, t_prepared) + ms(t_ui, t_encoded),
                ms(t_prepared, t_ui),
                ms(t_encoded, t_submitted),
                ms(t_submitted, t_end),
            ]);
            if presented {
                wall_render::startup::mark_once("first_frame_presented");
                if !draws.is_empty() && g.renderer.pipelines_ready() {
                    wall_render::startup::mark_once("first_terminal_frame_presented");
                }
            }
        }

        // A counted run can keep its last frame: GLYPH_WALL_SHOT=path.png
        // draws the same frame once more offscreen and saves it.
        let asked = self.pending_shot.take();
        let counted = (self.exit_after == Some(self.frames + 1))
            .then(|| std::env::var("GLYPH_WALL_SHOT").ok().map(PathBuf::from))
            .flatten();
        if asked.is_some() || counted.is_some() {
            g.renderer.wait_for_pipelines();
            for path in asked.iter().map(|(p, _)| p.clone()).chain(counted) {
                wall_render::renderer::render_wall_to_png_with_overlay(
                    &self.ctx,
                    &mut g.renderer,
                    &camera,
                    &wall_frame,
                    viewport,
                    1,
                    &path,
                    |enc, color_view| {
                        #[cfg(feature = "egui-ui")]
                        if let Some(ui) = g.ui.as_mut() {
                            if !ui_painted_on_gpu {
                                if let Some(painted) = ui_painted.as_mut() {
                                    ui.paint(
                                        &self.ctx.device,
                                        &self.ctx.queue,
                                        enc,
                                        color_view,
                                        painted,
                                    );
                                    ui_painted_on_gpu = true;
                                } else if ui.has_offscreen_frame(viewport) {
                                    ui.composite(enc, color_view);
                                }
                            } else if ui.has_offscreen_frame(viewport) {
                                ui.composite(enc, color_view);
                            }
                        }
                        #[cfg(not(feature = "egui-ui"))]
                        let _ = (enc, color_view);
                    },
                );
                // The window's surface is BGRA; the PNG writer assumed RGBA.
                if matches!(
                    g.config.format,
                    wgpu::TextureFormat::Bgra8UnormSrgb | wgpu::TextureFormat::Bgra8Unorm
                ) {
                    if let Ok(img) = image::open(&path) {
                        let mut rgba = img.to_rgba8();
                        for px in rgba.pixels_mut() {
                            px.0.swap(0, 2);
                        }
                        if let Err(e) = rgba.save(&path) {
                            log::warn!("could not rewrite {}: {e}", path.display());
                        }
                    }
                }
            }
            if let Some((path, responder)) = asked {
                responder.send(format!("OK: wrote {}", path.display()));
            }
        }
        #[cfg(feature = "egui-ui")]
        if !ui_painted_on_gpu {
            if let (Some(ui), Some(painted)) = (g.ui.as_mut(), ui_painted.as_mut()) {
                ui.sync_textures_only(&self.ctx.device, &self.ctx.queue, painted);
            }
        }
        #[cfg(feature = "egui-ui")]
        {
            let mut changed = false;
            let mut status_opened = false;
            if let (Some(wall), Some(terms)) = (&mut self.wall, &self.terms) {
                let lookup = screen_lookup(|id| terms.screen(id));
                let (verbs_changed, opened_status) = apply_panel_verbs_and_sync(
                    &mut self.panels,
                    wall,
                    self.agents.as_mut(),
                    &panel_verbs,
                    panel_egui_keys,
                    &lookup,
                );
                changed |= verbs_changed;
                status_opened |= opened_status;
                if let Some(agents) = &mut self.agents {
                    changed |=
                        agents.apply_panel_outputs(wall, &mut self.agent_panel_state, &agent_verbs);
                    if let Some(msg) = agents.take_notice() {
                        wall.notify(&msg);
                    }
                }
            }
            if status_opened {
                self.refresh_termd_status();
                changed = true;
            }
            if changed {
                self.apply_effects();
                self.redraw();
            }
        }
        self.sync_ime_cursor_area(&described);
        self.sync_macos_option_as_alt();
        self.frames += 1;
        self.scripted();
    }
}

#[cfg(test)]
mod render_id_tests {
    use super::*;
    use term_cells::Screen;
    use wall_render::renderer::WallFrame;
    use wall_render::style::WallStyle;

    #[test]
    fn render_ids_free_closed_and_reconnected_terminals_in_renderer() {
        let ctx = glyph_gpu::gpu::test_device::context();
        let mut renderer = WallRenderer::new(
            &ctx.device,
            &ctx.queue,
            &glyph_text::default_emoji_sheet(),
            wgpu::TextureFormat::Rgba8UnormSrgb,
            WallStyle::default(),
        );
        let mut ids = RenderIds::default();
        let cam = WallCamera::new(Vec2::ZERO, 20.0);
        let vp = (320, 200);
        let screen = Screen::new(40, 12);

        let draw = |rid: u64, x: f32| TerminalDraw {
            id: rid,
            screen: &screen,
            position: Vec2::new(x, 0.0),
            z: 1.0,
            scale: 1.0,
            focused: false,
            panel_opacity: Some(1.0),
            border_color: None,
            selection: None,
            hover_link: None,
            square_top: false,
            frame_size: None,
            frame_pad_scale: None,
        };

        assert_eq!(renderer.cached_terminal_count(), 0);

        // Two live terminals populate the GPU cache.
        let r1 = ids.id_for("t1");
        let r2 = ids.id_for("t2");
        assert_ne!(r1, r2);
        let _ = renderer.prepare(
            &ctx.device,
            &ctx.queue,
            vp,
            &cam,
            &WallFrame {
                terminals: &[draw(r1, -2.0), draw(r2, 2.0)],
                ..Default::default()
            },
        );
        assert_eq!(renderer.cached_terminal_count(), 2);

        // Closing t1 (News::Ended) frees its GPU buffer and returns count to 1.
        assert!(ids.remove_from("t1", Some(&mut renderer)));
        assert_eq!(renderer.cached_terminal_count(), 1);
        assert!(!ids.remove_from("t1", Some(&mut renderer)));

        // Spawning t3 after t1 closed gets a fresh monotonic id (never collides with t2).
        let r3 = ids.id_for("t3");
        assert_ne!(r3, r2);
        assert_ne!(r3, r1);
        let _ = renderer.prepare(
            &ctx.device,
            &ctx.queue,
            vp,
            &cam,
            &WallFrame {
                terminals: &[draw(r2, -2.0), draw(r3, 2.0)],
                ..Default::default()
            },
        );
        assert_eq!(renderer.cached_terminal_count(), 2);

        // Reconnect pruning retains only terminals still alive in termd.
        ids.retain_live(&["t3".to_string()], Some(&mut renderer));
        assert_eq!(renderer.cached_terminal_count(), 1);
        assert_eq!(ids.id_for("t3"), r3);

        // Reconnect with zero live terminals returns cached count all the way to baseline 0.
        ids.retain_live(&[], Some(&mut renderer));
        assert_eq!(renderer.cached_terminal_count(), 0);
    }
}

#[cfg(all(test, feature = "egui-ui"))]
mod pointer_fidelity_tests {
    use super::*;
    use wall_core::layout::Size;
    use wall_core::wall::TerminalAppeared;
    use wall_core::wall::Wall;
    use wall_core::wall::WallOptions as RulesOptions;

    #[cfg(feature = "egui-ui")]
    #[test]
    fn ui_frame_matches_ignores_canvas_only_churn_and_catches_panel_or_camera_changes() {
        let mut wall = Wall::in_memory(RulesOptions {
            viewport: Size::new(1600.0, 1000.0),
            scale_factor: 2.0,
            ..RulesOptions::default()
        });
        wall.terminal_appeared(TerminalAppeared::new("t1", 80, 24));
        let base = wall.frame();

        // Graph edges and messages in flight, the animating flag, paper grid, and camera motion (when
        // no panel tracks the camera) must all keep the cached UI frame valid.
        let mut pulsed = base.clone();
        pulsed.animating = !pulsed.animating;
        pulsed.camera.x += 42.0;
        pulsed.graph_edges.push(wall_core::wall::GraphEdgeFrame {
            kind: wall_core::graph::EdgeKind::Message,
            from: "a".to_string(),
            to: "b".to_string(),
            from_terminal: "t1".to_string(),
            to_terminal: "t1".to_string(),
            from_rect: base.terminals[0].body_rect,
            to_rect: base.terminals[0].body_rect,
            z: 1.0,
            count: 1,
            label: Some("hi".to_string()),
            points: vec![wall_core::geom::Point::new(0.0, 0.0)],
            faint: true,
            lit: false,
        });
        let p = wall_core::geom::Point::new(1.0, 1.0);
        pulsed
            .message_flights
            .push(wall_core::wall::MessageFlightFrame {
                from: "a".to_string(),
                to: "b".to_string(),
                from_terminal: "t1".to_string(),
                to_terminal: "t1".to_string(),
                points: vec![p, p],
                progress: 0.5,
                alpha: 1.0,
                head: p,
                trail: vec![p, p],
                z: 1.0,
                preview: "hi".to_string(),
            });
        assert!(ui_frame_matches(&base, &pulsed, false, false));
        // When an Agent View or hovered title bar tracks the camera, moving the
        // camera must invalidate the cached UI frame.
        assert!(!ui_frame_matches(&base, &pulsed, true, false));

        // Any change to panel state or notices must invalidate immediately.
        let mut noticed = base.clone();
        noticed.notice = Some("saved".to_string());
        assert!(!ui_frame_matches(&base, &noticed, false, false));
    }

    #[test]
    fn ime_preedit_geometry_uses_render_scale_and_letterboxed_cell_origin() {
        use wall_core::conn::Role;

        let mut wall = Wall::in_memory(RulesOptions {
            viewport: Size::new(1600.0, 1000.0),
            scale_factor: 2.0,
            ..RulesOptions::default()
        });
        let tid = "peer-a/rs-wall/t1";
        wall.terminal_appeared(TerminalAppeared::new(tid, 127, 40).with_role(Role::Attach));
        wall.terminal_resized(tid, 48, 28);
        let frame = wall.frame();
        let tf = frame.terminals.iter().find(|t| t.id == tid).unwrap();
        assert!(tf.is_letterboxed());
        let expected_fit = (127.0_f64 / 48.0).min(40.0 / 28.0);
        assert!((tf.fit_ratio - expected_fit).abs() < 1e-9);

        let cell_scale = 0.5_f32;
        let cell_w = 10.0_f32;
        let cell_h = 20.0_f32;
        let (tl, size) = ime_preedit_geometry(tf, 7, 3, cell_scale, cell_w, cell_h);
        let expected_scale = cell_scale * tf.render_scale() as f32;
        assert!((size.x - cell_w * expected_scale).abs() < 1e-4);
        assert!((size.y - cell_h * expected_scale).abs() < 1e-4);
        assert!(
            (tl.x - (tf.cell_origin.x as f32 + 7.0 * size.x)).abs() < 1e-3,
            "IME cursor x must follow letterboxed cell_origin + col * scaled cell_w"
        );
        assert!(
            (tl.y - (tf.cell_origin.y as f32 - 3.0 * size.y)).abs() < 1e-3,
            "IME cursor y must follow letterboxed cell_origin - row * scaled cell_h"
        );
    }

    #[test]
    fn ime_preedit_target_skips_focused_watch_and_non_live_panels() {
        use wall_core::conn::{PanelConnState, ReconnectReason, Role};

        let mut wall = Wall::in_memory(RulesOptions {
            viewport: Size::new(1600.0, 1000.0),
            scale_factor: 2.0,
            ..RulesOptions::default()
        });
        let tid = "peer-a/rs-wall/t1";
        wall.terminal_appeared(TerminalAppeared::new(tid, 80, 24).with_role(Role::Attach));
        assert!(!wall.run(format!("terminal.focus {tid}")).is_err());

        let f_attach = wall.frame();
        assert_eq!(
            ime_preedit_target(&f_attach).map(|t| t.id.as_str()),
            Some(tid),
            "focused live Attach panel accepts inline IME preedit"
        );

        assert!(wall.terminal_role(tid, Role::Watch));
        let f_watch = wall.frame();
        assert!(
            ime_preedit_target(&f_watch).is_none(),
            "focused live Watch panel must not draw inline IME preedit"
        );

        assert!(wall.terminal_role(tid, Role::Attach));
        assert!(wall.terminal_conn_state(
            tid,
            PanelConnState::Reconnecting {
                reason: ReconnectReason::HostOffline,
                host: Some("peer-a".into()),
            },
        ));
        let f_reconn = wall.frame();
        assert!(
            ime_preedit_target(&f_reconn).is_none(),
            "focused non-live panel must not draw inline IME preedit"
        );
    }
}

/// Returns the focused terminal that may render inline IME preedit composition: it must be live
/// and not read-only (`Role::Watch`).
pub(super) fn ime_preedit_target(described: &Described) -> Option<&wall_core::wall::TerminalFrame> {
    described
        .terminals
        .iter()
        .find(|t| t.focused && t.conn_state.is_live() && t.role != wall_core::conn::Role::Watch)
}

/// Computes the world-space cursor top-left and cell size for inline IME preedit composition,
/// honouring non-owner letterbox centering (`focused.cell_origin`) and `focused.render_scale()`.
pub(super) fn ime_preedit_geometry(
    focused: &wall_core::wall::TerminalFrame,
    cursor_col: u16,
    cursor_row: u16,
    cell_scale: f32,
    cell_width: f32,
    cell_height: f32,
) -> (Vec2, Vec2) {
    let scale = cell_scale * focused.render_scale() as f32;
    let cell_size = Vec2::new(cell_width * scale, cell_height * scale);
    let cursor_top_left = Vec2::new(
        focused.cell_origin.x as f32 + f32::from(cursor_col) * cell_size.x,
        focused.cell_origin.y as f32 - f32::from(cursor_row) * cell_size.y,
    );
    (cursor_top_left, cell_size)
}

#[cfg(feature = "egui-ui")]
fn apply_panel_verbs_and_sync(
    panels: &mut wall_ui::mount::Panels,
    wall: &mut wall_core::wall::Wall,
    mut agents: Option<&mut wall_agents::WallAgents>,
    panel_verbs: &[String],
    panel_egui_keys: bool,
    lookup: &dyn wall_core::wall::ScreenLookup,
) -> (bool, bool) {
    let mut changed = panels.sync_after_pass(wall, panel_egui_keys);
    let mut status_opened = false;
    if !panel_verbs.is_empty() {
        // The palette, menus and panels are a person's hands.
        {
            let mut person = wall.as_person();
            for verb in panel_verbs {
                if verb.starts_with("wall.status") {
                    status_opened = true;
                }
                let reply = match agents.as_deref_mut() {
                    Some(agents) => {
                        agents.run_verb_with_screens(&mut person, verb.as_str(), lookup)
                    }
                    None => person.run_with_screens(verb.as_str(), lookup),
                };
                panels.record_verb_reply(verb, &reply.text);
            }
        }
        // Re-sync `field_focus` after panel verbs (e.g. `wall.menu close`) so
        // `Wall::context_menu` and key routing do not see stale `FieldFocus::Input`
        // before the next draw.
        let _ = panels.sync_after_pass(wall, panel_egui_keys);
        changed = true;
    }
    (changed, status_opened)
}

#[cfg(all(test, feature = "egui-ui"))]
mod panel_sync_tests {
    use super::*;
    use wall_core::input::Mods;
    use wall_core::layout::Size;
    use wall_core::menu::Verdict;
    use wall_core::wall::{TerminalAppeared, Wall, WallOptions};

    #[test]
    fn panel_verb_menu_close_resyncs_field_focus_immediately() {
        let mut wall = Wall::in_memory(WallOptions {
            viewport: Size::new(1400.0, 900.0),
            ..WallOptions::default()
        });
        wall.terminal_appeared(TerminalAppeared::new("t1", 80, 24));
        let mut panels = wall_ui::mount::Panels::new();
        let lookup = screen_lookup(|_| None);

        // Open a context menu on the canvas; `wall.menu()` is now Some.
        let open_dec = wall.context_menu(40.0, 40.0, Mods::default());
        assert_eq!(open_dec.verdict, Verdict::Ours);
        assert!(wall.menu().is_some());

        // Simulate a panel frame that emits `wall.menu close`: the first `sync_after_pass`
        // sees the still-open menu and sets `FieldFocus::Input`, then the verb closes the
        // menu, and the post-verb `sync_after_pass` must immediately clear `field_focus`
        // back to `FieldFocus::None` before the next draw.
        let verbs = vec!["wall.menu close".to_owned()];
        let (changed, status_opened) =
            apply_panel_verbs_and_sync(&mut panels, &mut wall, None, &verbs, false, &lookup);
        assert!(changed);
        assert!(!status_opened);
        assert!(wall.menu().is_none());

        // Without the post-verb `sync_after_pass`, `field_focus` would still be
        // `FieldFocus::Input` and `wall.context_menu` would drop with `Verdict::Browser`.
        let next_dec = wall.context_menu(40.0, 40.0, Mods::default());
        assert_eq!(
            next_dec.verdict,
            Verdict::Ours,
            "post-verb sync_after_pass must clear FieldFocus::Input after `wall.menu close`"
        );
        assert!(wall.menu().is_some());
    }
}
