//! Presentation forward pass, per-output window preparation, title-bar draw-list caching,
//! terminal color overrides, live `arrange` pose overrides, and `WindowDraw` assembly.

use std::sync::Arc;
use std::time::Instant;

use glyph_compose::{CellSelection, SurfaceOverlay, WindowContent, WindowDraw};
use glyph_live_api::{HookKind, HostSnapshot, PoseOverride};
use glyph_ui::{TitleBarModel, TitleBarZLayer, TitleBarZPopout, UiDrawList};
use glyph_wm::{CameraProjection, ClipBox, OutputId, SurfaceId, WindowId, WorkspaceId};
use term_cells::Screen;

use crate::app::links::rgba_f32_to_u32;
use crate::app::terminals::local_terminal_badge_with_view;
use crate::app::StageApp;
use crate::providers::HostProvider;

/// One rendered HUD layer ready for composition and hit-region sharing.
pub(in crate::app) type BuiltHudLayer =
    (glyph_wm::LayerSurfaceId, glyph_wm::Rect2D, Arc<UiDrawList>);

#[derive(Clone, Debug, PartialEq, Eq)]
struct TitleBarCacheKey {
    surface_id: u64,
    title: String,
    app_id: String,
    focused: bool,
    urgent: bool,
    floating: bool,
    float_pinned: bool,
    width_bits: u32,
    leading_inset_bits: u32,
    tabs: Vec<(u64, String, bool)>,
    z_layers: Vec<TitleBarZLayer>,
    z_chat_action: Option<String>,
    z_popout: TitleBarZPopout,
    fleet_gen: u64,
    config_gen: u64,
    plugin_gen: u64,
}

/// Per-window cached title-bar `Arc<UiDrawList>` keyed by exact visual inputs.
#[derive(Clone, Debug)]
pub(in crate::app) struct CachedTitleBar {
    key: TitleBarCacheKey,
    pub(in crate::app) draw_list: Arc<UiDrawList>,
}

pub(in crate::app) struct PreparedWindow {
    pub(in crate::app) id: WindowId,
    pub(in crate::app) transform: glyph_wm::Transform3D,
    pub(in crate::app) bounds: glyph_wm::Bounds3D,
    pub(in crate::app) clip: Option<glyph_wm::ClipBox>,
    pub(in crate::app) focused: bool,
    pub(in crate::app) urgent: bool,
    pub(in crate::app) floating: bool,
    pub(in crate::app) kill_arm_progress: f32,
    pub(in crate::app) fullscreen: bool,
    pub(in crate::app) opacity: f32,
    pub(in crate::app) title_bar: Arc<UiDrawList>,
    pub(in crate::app) screen: Option<(Arc<Screen>, (f32, f32))>,
    pub(in crate::app) selection: Option<CellSelection>,
    pub(in crate::app) ui_draw_list: Option<Arc<UiDrawList>>,
    pub(in crate::app) texture: Option<glyph_port::ExternalTextureDesc>,
    pub(in crate::app) src_rect: Option<[f32; 4]>,
    pub(in crate::app) overlays: Vec<SurfaceOverlay>,
    pub(in crate::app) label: String,
}

/// Orthographic camera viewport slice used to project window title bars against macOS traffic
/// lights in flat 2D mode.
#[derive(Clone, Copy)]
struct OrthoCameraView {
    logical_size: (f32, f32),
    target: glam::Vec3,
    zoom: f32,
}

/// Per-frame invariant inputs shared across every window's title-bar lookup during
/// [`StageApp::prepare_base_windows`].
#[derive(Clone, Copy)]
struct TitleBarFrameContext {
    fleet_gen: u64,
    config_gen: u64,
    plugin_gen: u64,
    dock_occludes_traffic_lights: bool,
    traffic_light_inset: f32,
    traffic_light_band_height: f32,
    flat_ortho_camera: Option<OrthoCameraView>,
}

impl TitleBarFrameContext {
    fn macos_leading_inset(
        self,
        transform: glyph_wm::Transform3D,
        bounds: glyph_wm::Bounds3D,
    ) -> f32 {
        if !self.dock_occludes_traffic_lights
            || !self.traffic_light_inset.is_finite()
            || self.traffic_light_inset <= 0.0
        {
            return 0.0;
        }
        let Some(cam) = self.flat_ortho_camera else {
            return 0.0;
        };
        if !cam.zoom.is_finite() || cam.zoom <= 1e-4 {
            return 0.0;
        }
        let (vw, vh) = cam.logical_size;
        // `transform.translation` is the window's top-left corner in Stage world space
        // (+X right, +Y up). Project via the output's ortho camera so workspace grid origins,
        // output positions, RowSlide, and CameraPan all match.
        let screen_x = vw * 0.5 + (transform.translation.x - cam.target.x) * cam.zoom;
        let screen_y = vh * 0.5 - (transform.translation.y - cam.target.y) * cam.zoom;
        let screen_w = bounds.width * cam.zoom;
        let inset_px = self.traffic_light_inset;
        let band_h = self.traffic_light_band_height.max(0.0);
        if screen_y < band_h && screen_x < inset_px && screen_x + screen_w > 0.0 {
            let screen_overlap = (inset_px - screen_x).max(0.0);
            if (cam.zoom - 1.0).abs() <= f32::EPSILON {
                screen_overlap
            } else {
                screen_overlap / cam.zoom
            }
        } else {
            0.0
        }
    }
}

/// Per-window inputs needed to look up or build a cached title-bar draw list.
#[derive(Clone, Copy)]
struct TitleBarLookup {
    win_id: WindowId,
    surface: SurfaceId,
    focused: bool,
    urgent: bool,
    floating: bool,
    float_pinned: bool,
    width: f32,
    leading_inset: f32,
}

/// Extracted provider content (terminal screen + selection, external texture, and overlays)
/// collected for a single [`PreparedWindow`].
struct WindowProviderContent {
    screen: Option<(Arc<Screen>, (f32, f32))>,
    selection: Option<CellSelection>,
    ui_draw_list: Option<Arc<UiDrawList>>,
    texture: Option<glyph_port::ExternalTextureDesc>,
    src_rect: Option<[f32; 4]>,
    overlays: Vec<SurfaceOverlay>,
}

impl StageApp {
    /// Whether any active/renderable resident program will run in Phase 3 (`arrange`, `world`,
    /// or `hud`). When `false`, Phase 3 skips building `HostSnapshot` completely (true 0-cost
    /// suspension) while still executing O(1) automatic teardown paths.
    pub(in crate::app) fn has_live_render_work(&self) -> bool {
        cfg!(relax)
            && (self.live.has_active_hook(HookKind::Arrange)
                || self.live.has_active_hook(HookKind::World)
                || self.live.has_renderable_hud())
    }

    /// Phase 3: Ordered Presentation Forward Pass (`arrange` -> `world` -> `hud`) with
    /// automatic teardown whenever a resident program is disabled, hook-muted, unloaded, or
    /// faulted. Re-snapshots once before Phase 3 so every render hook observes consistent
    /// post-effect truth at 0-frame latency.
    pub(in crate::app) fn run_presentation_forward_pass(
        &mut self,
        output_id: OutputId,
    ) -> (Vec<PreparedWindow>, bool, Vec<BuiltHudLayer>) {
        self.sync_ui_char_aspect();
        let mut prepared = self.prepare_base_windows(output_id);
        let has_render_live = self.has_live_render_work();
        let frame_snap = if has_render_live {
            let arrange_dt = if self.live.has_active_hook(HookKind::Arrange) {
                let now = Instant::now();
                self.live_last_arrange
                    .replace(now)
                    .map_or(0.0, |prev| prev.elapsed().as_secs_f32().clamp(0.0, 0.1))
            } else {
                self.live_last_arrange = None;
                0.0
            };
            Some(self.build_live_snapshot_for_frame(output_id, arrange_dt, &prepared))
        } else {
            self.live_last_arrange = None;
            None
        };

        // Phase 3a: Arrange (exclusive owner; automatic teardown to WmState poses when inactive).
        self.apply_live_window_poses(
            output_id,
            &mut prepared,
            frame_snap.as_ref().map(Arc::clone),
        );

        // Phase 3b: World (exclusive owner; automatic teardown via world_field.clear_active()).
        let world_active = self.sync_live_world(output_id, frame_snap.as_ref().map(Arc::clone));

        // Phase 3c: Hud (additive in deterministic name order; sees updated world_stats).
        let hud_snap = match (frame_snap, world_active) {
            (Some(snap), true) if self.live.has_renderable_hud() => {
                let mut updated = (*snap).clone();
                updated.world_stats = self.world_field.stats_snapshot(
                    u32::try_from(self.live.loaded_count()).unwrap_or(u32::MAX),
                    self.live.guest_code_revision(),
                );
                Some(Arc::new(updated))
            }
            (snap, _) => snap,
        };
        let built_huds = self.build_hud_for_output(output_id, hud_snap);
        let _ = self.flush_live_fault_events();
        self.flush_plugin_runtime_events();
        (prepared, world_active, built_huds)
    }

    /// Stamps the advance of the font the compositor draws with onto the theme the chrome is
    /// built with (`ThemeTokens::char_aspect`), so every `glyph-ui` builder measures text as
    /// it will be drawn. The same source the Guide and the File Viewer take theirs from. Draw
    /// lists cached under another advance are dropped.
    pub(in crate::app) fn sync_ui_char_aspect(&mut self) {
        let aspect = self.compositor_font_aspect();
        if (self.live_config.theme.char_aspect - aspect).abs() <= 1e-6 {
            return;
        }
        self.live_config.theme.char_aspect = aspect;
        self.titlebar_cache.clear();
        for out in self.outputs.values_mut() {
            out.cached_dock = None;
            out.cached_minimap = None;
        }
    }

    pub(in crate::app) fn prepare_base_windows(
        &mut self,
        output_id: OutputId,
    ) -> Vec<PreparedWindow> {
        let mut win_ids = Vec::new();
        let show_neighbors = self.camera_shows_neighbor_workspaces(output_id);
        {
            let Some(out) = self.wm.outputs.get(&output_id) else {
                return Vec::new();
            };
            let single = [out.active_workspace];
            let ws_slice: &[WorkspaceId] = if show_neighbors {
                out.workspaces.as_slice()
            } else {
                &single
            };
            for &ws_id in ws_slice {
                if let Some(ws) = self.wm.workspaces.get(&ws_id) {
                    let tiled_start = win_ids.len();
                    ws.layout.for_each_window(&mut |wid| win_ids.push(wid));
                    // Emit tiled Z-stack layers back-to-front (higher `z_stack_depth` first) so
                    // translucent borders, shadows, and 3D back cards always composite behind the
                    // front card of each pane slot.
                    win_ids[tiled_start..].sort_by(|a, b| {
                        let da = self.wm.windows.get(a).map_or(0, |w| w.z_stack_depth);
                        let db = self.wm.windows.get(b).map_or(0, |w| w.z_stack_depth);
                        db.cmp(&da)
                    });
                    win_ids.extend_from_slice(&ws.floating);
                }
            }
        }

        let now = Instant::now();
        let dock_cfg = self.dock_config_for(output_id);
        let title_ctx = TitleBarFrameContext {
            fleet_gen: self.fleet.generation(),
            config_gen: self.config_gen,
            plugin_gen: self.ui_plugins.plugin_gen(),
            dock_occludes_traffic_lights: cfg!(target_os = "macos")
                && (dock_cfg.collapsed || dock_cfg.side != glyph_ui::DockSide::Left),
            traffic_light_inset: self.screens.traffic_light_inset_for(output_id),
            traffic_light_band_height: self.screens.traffic_light_band_height(),
            flat_ortho_camera: self
                .wm
                .outputs
                .get(&output_id)
                .filter(|out| !out.overview && self.wm.projection == CameraProjection::Ortho)
                .and_then(|_| self.screens.get(output_id))
                .map(|s| OrthoCameraView {
                    logical_size: s.logical_size,
                    target: s.camera.target,
                    zoom: s.camera.zoom,
                }),
        };
        let mut fleet_view: Option<crate::fleet_bridge::FleetView> = None;
        let mut prepared = Vec::with_capacity(win_ids.len());
        for win_id in win_ids {
            let (
                win_surface,
                win_focused,
                win_urgent,
                win_floating,
                win_float_pinned,
                win_fullscreen,
                anim,
            ) = {
                let Some(win) = self.wm.windows.get(&win_id) else {
                    continue;
                };
                if !win.visible {
                    continue;
                }
                (
                    win.surface,
                    win.flags.focused,
                    win.flags.urgent,
                    win.flags.floating,
                    win.flags.float_pinned,
                    win.flags.fullscreen,
                    self.animator.visual_window(win),
                )
            };
            let leading_inset = title_ctx.macos_leading_inset(anim.transform, anim.bounds);
            let title_bar = self.resolve_window_title_bar(
                TitleBarLookup {
                    win_id,
                    surface: win_surface,
                    focused: win_focused,
                    urgent: win_urgent,
                    floating: win_floating,
                    float_pinned: win_float_pinned,
                    width: anim.bounds.width,
                    leading_inset,
                },
                title_ctx,
                &mut fleet_view,
            );
            if !self
                .window_titlebars
                .get(&win_id)
                .is_some_and(|prev| Arc::ptr_eq(prev, &title_bar))
            {
                self.window_titlebars.insert(win_id, Arc::clone(&title_bar));
            }
            let label = self
                .wm
                .windows
                .get(&win_id)
                .map_or_else(String::new, |w| w.title.clone());
            let content = self.prepare_window_provider_content(win_id, win_surface);
            let kill_arm_progress = self
                .kill_arm
                .progress(&self.window_kill_target(win_id), now);
            prepared.push(PreparedWindow {
                id: win_id,
                transform: anim.transform,
                bounds: anim.bounds,
                clip: anim.clip,
                focused: win_focused,
                urgent: win_urgent,
                floating: win_floating,
                kill_arm_progress,
                fullscreen: win_fullscreen,
                opacity: anim.opacity,
                title_bar,
                screen: content.screen,
                selection: content.selection,
                ui_draw_list: content.ui_draw_list,
                texture: content.texture,
                src_rect: content.src_rect,
                overlays: content.overlays,
                label,
            });
        }
        prepared
    }

    fn resolve_window_title_bar(
        &mut self,
        lookup: TitleBarLookup,
        ctx: TitleBarFrameContext,
        fleet_view: &mut Option<crate::fleet_bridge::FleetView>,
    ) -> Arc<UiDrawList> {
        let TitleBarLookup {
            win_id,
            surface: win_surface,
            focused: win_focused,
            urgent: win_urgent,
            floating: win_floating,
            float_pinned: win_float_pinned,
            width,
            leading_inset,
        } = lookup;
        let width_bits = width.to_bits();
        let leading_inset_bits = leading_inset.to_bits();
        let tab_ids = self.wm.tab_siblings(win_id);
        let (win_title, win_app_id) = match self.wm.windows.get(&win_id) {
            Some(win) => (win.title.clone(), win.app_id.clone()),
            None => return Arc::new(UiDrawList::default()),
        };
        let fv = fleet_view.get_or_insert_with(|| self.fleet.view());
        let (z_layers, z_chat_action, z_popout) =
            self.build_titlebar_z_stack_state(win_id, win_surface, &win_title, fv);

        let cached_hit = self.titlebar_cache.get(&win_id).and_then(|cached| {
            let k = &cached.key;
            let tabs_match = k.tabs.len() == tab_ids.len()
                && k.tabs
                    .iter()
                    .zip(&tab_ids)
                    .all(|((ctid, ctitle, cactive), &tid)| {
                        *ctid == tid.0
                            && *cactive == (tid == win_id)
                            && self
                                .wm
                                .windows
                                .get(&tid)
                                .is_some_and(|tw| tw.title == *ctitle)
                    });
            (k.surface_id == win_surface.0
                && k.focused == win_focused
                && k.urgent == win_urgent
                && k.floating == win_floating
                && k.float_pinned == win_float_pinned
                && k.width_bits == width_bits
                && k.leading_inset_bits == leading_inset_bits
                && k.fleet_gen == ctx.fleet_gen
                && k.config_gen == ctx.config_gen
                && k.plugin_gen == ctx.plugin_gen
                && k.title == win_title
                && k.app_id == win_app_id
                && k.z_layers == z_layers
                && k.z_chat_action == z_chat_action
                && k.z_popout == z_popout
                && tabs_match)
                .then(|| Arc::clone(&cached.draw_list))
        });

        if let Some(dl) = cached_hit {
            return dl;
        }

        let tabs: Vec<(u64, String, bool)> = tab_ids
            .into_iter()
            .filter_map(|tid| {
                let tw = self.wm.windows.get(&tid)?;
                Some((tid.0, tw.title.clone(), tid == win_id))
            })
            .collect();
        let status_badge =
            local_terminal_badge_with_view(fv, self.providers.get(&win_surface), &win_title);
        let title_model = TitleBarModel {
            window_id: win_id.0,
            title: win_title,
            app_id: win_app_id,
            focused: win_focused,
            urgent: win_urgent,
            tabs: tabs.clone(),
            status_badge,
            leading_inset,
            floating: win_floating,
            float_pinned: win_float_pinned,
            z_layers: z_layers.clone(),
            z_chat_action: z_chat_action.clone(),
            z_popout: z_popout.clone(),
        };
        let dl = Arc::new(self.ui_plugins.build_title_bar(
            &title_model,
            width,
            &self.live_config.theme,
        ));
        let key = TitleBarCacheKey {
            surface_id: win_surface.0,
            title: title_model.title,
            app_id: title_model.app_id,
            focused: win_focused,
            urgent: win_urgent,
            floating: win_floating,
            float_pinned: win_float_pinned,
            width_bits,
            leading_inset_bits,
            tabs,
            z_layers,
            z_chat_action,
            z_popout,
            fleet_gen: ctx.fleet_gen,
            config_gen: ctx.config_gen,
            plugin_gen: ctx.plugin_gen,
        };
        self.titlebar_cache.insert(
            win_id,
            CachedTitleBar {
                key,
                draw_list: Arc::clone(&dl),
            },
        );
        dl
    }

    fn prepare_window_provider_content(
        &mut self,
        win_id: WindowId,
        win_surface: SurfaceId,
    ) -> WindowProviderContent {
        if let Some(HostProvider::AgentChat(chat)) = self.providers.get_mut(&win_surface) {
            chat.sync_theme(&self.live_config.theme);
        }
        let (raw_screen, selection, ui_draw_list, texture, src_rect, overlays) =
            match self.providers.get(&win_surface) {
                Some(slot) => {
                    let s = slot.as_provider().cell_screen().zip(slot.cell_size());
                    let sel = match slot {
                        HostProvider::Terminal(term) => {
                            let (sel_bg, sel_fg) = if self.live_config.terminal.override_colors {
                                (
                                    rgba_f32_to_u32(self.live_config.terminal.selection_bg),
                                    rgba_f32_to_u32(self.live_config.terminal.selection_fg),
                                )
                            } else {
                                (
                                    rgba_f32_to_u32(self.live_config.theme.bg_selected.0),
                                    rgba_f32_to_u32(self.live_config.theme.text_primary.0),
                                )
                            };
                            term.selection_bounds().map(|b| CellSelection {
                                start_row: b.start_row,
                                start_col: b.start_col,
                                end_row: b.end_row,
                                end_col: b.end_col,
                                block: b.block,
                                bg: sel_bg,
                                fg: Some(sel_fg),
                            })
                        }
                        _ => None,
                    };
                    let ui_dl = slot.ui_draw_list();
                    let t = slot.as_provider().external_texture();
                    let sr = slot.as_provider().texture_src_rect();
                    let o = slot.overlays();
                    (s, sel, ui_dl, t, sr, o)
                }
                None => (None, None, None, None, None, Vec::new()),
            };
        let screen = raw_screen.map(|(scr, cell_size)| {
            let hovered = self.screen_with_hovered_link(win_id, win_surface, &scr);
            let colored = apply_terminal_color_overrides(&hovered, &self.live_config.terminal);
            (colored, cell_size)
        });
        WindowProviderContent {
            screen,
            selection,
            ui_draw_list,
            texture,
            src_rect,
            overlays,
        }
    }

    /// Phase 3a: run the single active `arrange` owner over prepared windows and recompute
    /// oriented clip boxes. When no active `arrange` owner exists, windows keep their exact
    /// baseline `WmState` poses (automatic teardown).
    fn apply_live_window_poses(
        &mut self,
        output_id: OutputId,
        prepared: &mut [PreparedWindow],
        frame_snapshot: Option<Arc<HostSnapshot>>,
    ) {
        if !cfg!(relax) || prepared.is_empty() || !self.live.has_active_hook(HookKind::Arrange) {
            if self.active_overlay_output() == Some(output_id)
                || self.wm.windows.is_empty()
                || !self.live.has_active_hook(HookKind::Arrange)
            {
                self.live_pose_wants_tick = false;
                self.live_last_arrange = None;
            }
            return;
        }
        let Some(frame_snapshot) = frame_snapshot else {
            return;
        };
        let pass = self.live.run_arrange(frame_snapshot);
        self.push_deferred_live_effects(pass.deferred_effects);
        self.live_pose_wants_tick = pass.wants_tick;
        for (pw, ov) in prepared.iter_mut().zip(pass.overrides) {
            if let Some(ov) = ov {
                apply_live_pose_override(pw, ov);
            }
        }
    }

    /// Whether `layer_id` belongs to a host-owned WM HUD layer (dock/minimap/palette) eligible
    /// for `parse_hud_hit_action`. Excludes modal overlays, `perf_hud_layer`, `UiTemplate`s, and
    /// sandboxed live guest HUD layers (`LIVE_HUD_LAYER_BASE`) so guest hit IDs like `close:7`
    /// can never bypass `LiveEffect`'s allowlist.
    pub(in crate::app) fn is_wm_hud_hit_layer(&self, layer_id: glyph_wm::LayerSurfaceId) -> bool {
        layer_id != self.perf_hud_layer
            && layer_id != self.empty_viewport_layer
            && layer_id != self.settings_layer
            && layer_id != self.guide_layer
            && layer_id != self.viewer_layer
            && layer_id != self.spawn_modal_layer
            && !Self::is_live_hud_layer(layer_id)
            && !self.templates.values().any(|(lid, _)| *lid == layer_id)
    }

    /// Observe the single focused terminal cursor in `prepared` for `output_id` and update its
    /// per-output Rex-style cursor comet-trail spring tracker (launching on cross-pane switches
    /// or `>= 2`-cell jumps, clearing when no terminal cursor is focused or when disabled).
    pub(in crate::app) fn observe_cursor_trail_for_output(
        &mut self,
        output_id: OutputId,
        prepared: &[PreparedWindow],
    ) {
        let observed = prepared.iter().find_map(|pw| {
            if !pw.focused {
                return None;
            }
            let (screen, cell_size) = pw.screen.as_ref()?;
            let title_h = if pw.fullscreen {
                0.0
            } else {
                pw.title_bar.size.1.clamp(0.0, pw.bounds.height)
            };
            crate::cursor_trail::resolve_terminal_cursor_world(
                pw.id,
                pw.transform,
                (0.0, title_h),
                screen,
                *cell_size,
            )
        });
        let enabled = self.live_config.anim.enabled;
        let mode = self.live_config.compose.cursor_trail;
        let duration = self.live_config.compose.cursor_trail_duration;
        if let Some(out) = self.outputs.get_mut(&output_id) {
            out.cursor_trail.observe(observed, enabled, mode, duration);
        }
    }

    pub(in crate::app) fn build_window_draws<'a>(
        prepared: &'a [PreparedWindow],
        closing_ghosts: &'a [crate::closing_ghost::ClosingGhostDraw],
        placeholder_color: [f32; 4],
        unfocused_hollow_cursor: bool,
    ) -> Vec<WindowDraw<'a>> {
        let ghost_to_draw = |g: &'a crate::closing_ghost::ClosingGhostDraw| -> WindowDraw<'a> {
            let content = if let Some((screen, cell_size)) = &g.screen {
                WindowContent::Terminal {
                    screen: screen.as_ref(),
                    cell_size: *cell_size,
                    cursor_visible: false,
                    cursor_focused: false,
                    selection: None,
                }
            } else if let Some(dl) = &g.ui_draw_list {
                WindowContent::Ui(dl.as_ref())
            } else {
                WindowContent::Placeholder {
                    color: placeholder_color,
                    label: &g.label,
                }
            };
            WindowDraw {
                id: g.ghost_id,
                transform: g.transform,
                bounds: g.bounds,
                clip: g.clip,
                focused: g.focused,
                urgent: false,
                floating: g.floating,
                kill_arm_progress: 0.0,
                opacity: g.opacity,
                title_bar: (!g.fullscreen).then_some(g.title_bar.as_ref()),
                content,
                overlays: &[],
                glyph_mode: None,
            }
        };

        let mut draws = Vec::with_capacity(prepared.len() + closing_ghosts.len());
        // Tiled closing ghosts draw behind live panes so expanding neighbors glide cleanly over them.
        for g in closing_ghosts.iter().filter(|g| !g.floating) {
            draws.push(ghost_to_draw(g));
        }
        for pw in prepared {
            let content = if let Some((screen, cell_size)) = &pw.screen {
                WindowContent::Terminal {
                    screen: screen.as_ref(),
                    cell_size: *cell_size,
                    cursor_visible: screen.cursor.visible
                        && (pw.focused || unfocused_hollow_cursor),
                    cursor_focused: pw.focused,
                    selection: pw.selection,
                }
            } else if let Some(dl) = &pw.ui_draw_list {
                WindowContent::Ui(dl.as_ref())
            } else if let Some(tex) = pw.texture {
                WindowContent::Texture {
                    texture_id: tex.texture_id,
                    size_px: (tex.width, tex.height),
                    expect_px: tex.expect_px,
                    premultiplied: tex.premultiplied,
                    src_rect: pw.src_rect,
                }
            } else {
                WindowContent::Placeholder {
                    color: placeholder_color,
                    label: &pw.label,
                }
            };
            draws.push(WindowDraw {
                id: pw.id,
                transform: pw.transform,
                bounds: pw.bounds,
                clip: pw.clip,
                focused: pw.focused,
                urgent: pw.urgent,
                floating: pw.floating,
                kill_arm_progress: pw.kill_arm_progress,
                opacity: pw.opacity,
                title_bar: (!pw.fullscreen).then_some(pw.title_bar.as_ref()),
                content,
                overlays: &pw.overlays,
                glyph_mode: None,
            });
        }
        // Floating closing ghosts draw after live tiled panes so their fade blends cleanly over them.
        for g in closing_ghosts.iter().filter(|g| g.floating) {
            draws.push(ghost_to_draw(g));
        }
        draws
    }
}

/// Apply a guest [`PoseOverride`] onto a prepared window slab and recompute its oriented
/// [`ClipBox`] so angled 3D slabs never clip against their pre-override flat bounds.
pub(super) fn apply_live_pose_override(pw: &mut PreparedWindow, ov: PoseOverride) {
    let finite = |v: f32, fallback: f32| if v.is_finite() { v } else { fallback };
    pw.transform.translation = glam::Vec3::new(
        finite(ov.translation[0], pw.transform.translation.x).clamp(-100_000.0, 100_000.0),
        finite(ov.translation[1], pw.transform.translation.y).clamp(-100_000.0, 100_000.0),
        finite(ov.translation[2], pw.transform.translation.z).clamp(-100_000.0, 100_000.0),
    );
    let yaw = finite(ov.euler_ypr[0], 0.0);
    let pitch = finite(ov.euler_ypr[1], 0.0);
    let roll = finite(ov.euler_ypr[2], 0.0);
    pw.transform.rotation = glam::Quat::from_euler(glam::EulerRot::YXZ, yaw, pitch, roll);
    pw.transform.scale = finite(ov.scale, pw.transform.scale).clamp(0.05, 8.0);
    pw.opacity = finite(ov.opacity, pw.opacity).clamp(0.0, 1.0);
    pw.clip = Some(ClipBox::from_slab(pw.transform, pw.bounds));
}

/// Apply optional Stage terminal color overrides to a [`Screen`], remapping only cells whose
/// foreground/background match the daemon's defaults so explicit ANSI/truecolor highlights stay
/// untouched. Returns a cloned `Arc` with zero allocation when `cfg.override_colors` is `false`.
pub(in crate::app) fn apply_terminal_color_overrides(
    screen: &Arc<Screen>,
    cfg: &crate::live_config::TerminalConfig,
) -> Arc<Screen> {
    if !cfg.override_colors {
        return Arc::clone(screen);
    }
    let old_bg_rgb = screen.default_bg & 0x00FF_FFFF;
    let old_fg_rgb = screen.default_fg & 0x00FF_FFFF;
    let new_bg = rgba_f32_to_u32(cfg.bg_color) | 0xFF00_0000;
    let new_fg = rgba_f32_to_u32(cfg.fg_color) | 0xFF00_0000;
    let new_cursor = rgba_f32_to_u32(cfg.cursor_color);

    let mut cloned = (**screen).clone();
    cloned.default_bg = new_bg;
    cloned.default_fg = new_fg;
    cloned.cursor_color = new_cursor;
    for style in &mut cloned.styles {
        let inverse = (style.attrs & term_cells::attrs::INVERSE) != 0;
        let bg_match = if inverse { old_fg_rgb } else { old_bg_rgb };
        let bg_repl = if inverse { new_fg } else { new_bg };
        let fg_match = if inverse { old_bg_rgb } else { old_fg_rgb };
        let fg_repl = if inverse { new_bg } else { new_fg };
        if (style.bg & 0x00FF_FFFF) == bg_match && (style.bg >> 24) != 0 {
            style.bg = bg_repl;
        }
        if (style.fg & 0x00FF_FFFF) == fg_match && (style.fg >> 24) != 0 {
            style.fg = fg_repl;
        }
    }
    // Fold override values deterministically into `generation`, `styles_gen`, AND every `row_gen`
    // entry so unchanged frames preserve incremental updates while live Color Picker drags
    // (including fg-only edits) force a full row rebuild immediately.
    let tag = ((u64::from(new_bg) << 32)
        ^ u64::from(new_fg)
        ^ u64::from(new_cursor).rotate_left(17)
        ^ 0x9E37_79B9_7F4A_7C15)
        .max(1);
    cloned.styles_gen = cloned.styles_gen.wrapping_add(tag);
    cloned.generation = cloned.generation.wrapping_add(tag);
    for rg in &mut cloned.row_gen {
        *rg = rg.wrapping_add(tag);
    }
    Arc::new(cloned)
}

#[cfg(test)]
mod macos_inset_tests {
    use super::*;
    use crate::macos_traffic_lights::TrafficLightLayout;

    fn ctx_with(layout: TrafficLightLayout, zoom: f32, target_x: f32) -> TitleBarFrameContext {
        TitleBarFrameContext {
            fleet_gen: 0,
            config_gen: 0,
            plugin_gen: 0,
            dock_occludes_traffic_lights: true,
            traffic_light_inset: layout.leading_inset,
            traffic_light_band_height: layout.band_height,
            flat_ortho_camera: Some(OrthoCameraView {
                logical_size: (1280.0, 800.0),
                target: glam::Vec3::new(target_x, -400.0, 0.0),
                zoom,
            }),
        }
    }

    fn close(a: f32, b: f32) {
        assert!((a - b).abs() < 1e-4, "{a} != {b}");
    }

    #[test]
    fn titlebar_macos_leading_inset_tracks_scroll_pan_band_and_zoom() {
        let layout = TrafficLightLayout::for_chrome(8.0, 24.0); // inset = 80, band = 36
        let bounds = glyph_wm::Bounds3D::flat(600.0, 784.0);

        // 1. Default leading pane at (pad=8, pad=8), zoom = 1.0 -> exact inset = 80 - 8 = 72.
        let ctx1 = ctx_with(layout, 1.0, 640.0);
        let at_pad = glyph_wm::Transform3D::from_translation(glam::Vec3::new(8.0, -8.0, 0.0));
        close(ctx1.macos_leading_inset(at_pad, bounds), 72.0);

        // 2. Smooth translation as pane pans right past the traffic-light clearance.
        let half_clear = glyph_wm::Transform3D::from_translation(glam::Vec3::new(40.0, -8.0, 0.0));
        close(ctx1.macos_leading_inset(half_clear, bounds), 40.0);
        let fully_clear = glyph_wm::Transform3D::from_translation(glam::Vec3::new(80.0, -8.0, 0.0));
        close(ctx1.macos_leading_inset(fully_clear, bounds), 0.0);

        // 3. Pane scrolled partially past the left edge (screen_x = -20): inset grows cleanly to
        //    80 - (-20) = 100 pane-local px so inner items stay right of window x = 80.
        let panned_left = ctx_with(layout, 1.0, 668.0); // screen_x = 640 + (8 - 668) = -20
        close(panned_left.macos_leading_inset(at_pad, bounds), 100.0);

        // 4. Lower stacked pane below band_height (screen_y = 400 >= 36) -> 0 inset.
        let lower_pane = glyph_wm::Transform3D::from_translation(glam::Vec3::new(8.0, -400.0, 0.0));
        close(ctx1.macos_leading_inset(lower_pane, bounds), 0.0);

        // 5. Zoomed camera divides screen overlap by `cam.zoom` so pane-local inset maps back to
        //    the exact screen clearance (`screen_x + local_inset * zoom == 80`).
        //    At zoom = 2.0, target = (320, -200): world (8, -8) projects to:
        //      screen_x = 640 + (8 - 320) * 2 = 16, screen_y = 400 - (-8 + 200) * 2 = 16 (< 36).
        let ctx_zoom2 = TitleBarFrameContext {
            flat_ortho_camera: Some(OrthoCameraView {
                logical_size: (1280.0, 800.0),
                target: glam::Vec3::new(320.0, -200.0, 0.0),
                zoom: 2.0,
            }),
            ..ctx1
        };
        let local_inset = ctx_zoom2.macos_leading_inset(at_pad, bounds);
        close(local_inset, (80.0 - 16.0) / 2.0);
        close(16.0 + local_inset * 2.0, 80.0);

        // 6. Native fullscreen (measured inset = 0) produces 0 inset.
        let ctx_fs = TitleBarFrameContext {
            traffic_light_inset: 0.0,
            ..ctx1
        };
        close(ctx_fs.macos_leading_inset(at_pad, bounds), 0.0);
    }
}
