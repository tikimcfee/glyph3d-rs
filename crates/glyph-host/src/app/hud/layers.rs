//! Per-output HUD layer assembly, empty-viewport cue, cached dock/minimap draw lists, and
//! top-of-stack overlay composition (`PerfHud`, live templates, resident HUD cards, Settings,
//! Guide, File Viewer, Fleet Spawn Modal, Command Palette, and context menu).

use std::hash::{DefaultHasher, Hash, Hasher};
use std::sync::Arc;
use std::time::Instant;

use glyph_live_api::HostSnapshot;
use glyph_ui::{DockTab, UiDrawList};
use glyph_wm::{LayerSurfaceId, OutputId, PlacedLayer, SurfaceId, WindowId};

use crate::app::output::{CachedDockDraw, CachedMinimapDraw, MinimapCacheKey};
use crate::app::{
    build_dock_collapsed_tab, build_dock_sidebar_with_bounds, build_empty_viewport_cue,
    EmptyViewportCueModel, LayerZ, MinimapModel, MinimapWindow, MinimapWorkspace, Rect2D, StageApp,
};
use crate::keybinds::KeybindAction;

/// Stack-backed snapshot of an output's placed WM layers avoiding heap allocation in the common
/// case of at most 8 layers while falling back to a `Vec` when exceeded.
struct PlacedLayerBuf {
    inline: [PlacedLayer; 8],
    inline_len: usize,
    overflow: Vec<PlacedLayer>,
}

impl PlacedLayerBuf {
    fn from_slice(slice: &[PlacedLayer]) -> Self {
        let dummy = PlacedLayer {
            id: LayerSurfaceId(0),
            surface: SurfaceId(0),
            layer: LayerZ::Top,
            rect: Rect2D::new(0.0, 0.0, 0.0, 0.0),
        };
        let mut inline = [dummy; 8];
        if slice.len() <= inline.len() {
            inline[..slice.len()].copy_from_slice(slice);
            Self {
                inline,
                inline_len: slice.len(),
                overflow: Vec::new(),
            }
        } else {
            Self {
                inline,
                inline_len: 0,
                overflow: slice.to_vec(),
            }
        }
    }

    fn as_slice(&self) -> &[PlacedLayer] {
        if self.overflow.is_empty() {
            &self.inline[..self.inline_len]
        } else {
            &self.overflow
        }
    }
}

impl StageApp {
    pub(in crate::app) fn build_hud_for_output(
        &mut self,
        output_id: OutputId,
        frame_snapshot: Option<Arc<HostSnapshot>>,
    ) -> Vec<(LayerSurfaceId, Rect2D, Arc<UiDrawList>)> {
        let (working_area, placed_buf, logical_size, active_empty_cue) = {
            let Some(out) = self.wm.outputs.get(&output_id) else {
                return Vec::new();
            };
            let (working_area, placed_slice) = self.wm.layers_for_output_cached(output_id);
            let placed_buf = PlacedLayerBuf::from_slice(placed_slice);
            let logical_size = out.logical_size;
            let active_empty_cue = (!out.overview
                && !self.world_field.is_active()
                && working_area.width >= 120.0
                && working_area.height >= 96.0
                && self
                    .wm
                    .workspaces
                    .get(&out.active_workspace)
                    .is_some_and(glyph_wm::Workspace::is_empty))
            .then(|| {
                let (grid_r, grid_c) = self.wm.active_grid_pos(output_id).unwrap_or((0, 0));
                let mod_label = self
                    .keybinds
                    .wm_mod()
                    .display_label_for(cfg!(target_os = "macos"));
                let cue_opacity = if !self.live_config.anim.enabled {
                    1.0
                } else {
                    self.outputs
                        .get(&output_id)
                        .filter(|o| o.empty_cue_workspace == Some(out.active_workspace))
                        .map_or(0.0, |o| o.empty_cue_opacity)
                };
                let cue_model = EmptyViewportCueModel {
                    grid_row: grid_r + 1,
                    grid_col: grid_c + 1,
                    spawn_shortcut: self.keybinds.display_for(KeybindAction::SpawnTerminal),
                    nav_hint: format!("{mod_label}+Arrows / H J L to navigate"),
                    pad: self.wm.pad,
                    opacity: cue_opacity,
                    fleet_enabled: self.fleet.is_enabled(),
                };
                Arc::new(build_empty_viewport_cue(
                    &cue_model,
                    (working_area.width, working_area.height),
                    &self.live_config.theme,
                ))
            });
            (working_area, placed_buf, logical_size, active_empty_cue)
        };
        let placed_layers = placed_buf.as_slice();
        let hud_ids = self.outputs.get(&output_id).map(|o| o.hud);

        let mut built = Vec::with_capacity(placed_layers.len() + 1);
        if let Some(cue_dl) = active_empty_cue {
            if let Some(out_state) = self.outputs.get_mut(&output_id) {
                out_state.empty_viewport_cue = Some((working_area, Arc::clone(&cue_dl)));
            }
            built.push((self.empty_viewport_layer, working_area, cue_dl));
        } else if let Some(out_state) = self.outputs.get_mut(&output_id) {
            out_state.empty_viewport_cue = None;
        }

        let now = Instant::now();
        let anim_enabled = self.live_config.anim.enabled;
        if !anim_enabled {
            if let Some(dock) = self.dock_for_mut(output_id) {
                let _ = dock.snap_all_animations();
            }
        }
        let dock_cfg = self.dock_config_for(output_id).clone();
        let dock_active_tab = self
            .dock_for(output_id)
            .map_or(DockTab::Workspace, crate::dock::DockController::active_tab);
        let dock_animating_before = self
            .dock_for(output_id)
            .is_some_and(crate::dock::DockController::is_animating);
        let dock_cache_allowed = !self.kill_arm.is_active(now)
            && !dock_animating_before
            && dock_active_tab != DockTab::Apps
            && self.live.loaded_count() == 0;

        for placed in placed_layers {
            if !matches!(placed.layer, LayerZ::Top | LayerZ::Overlay) {
                continue;
            }
            let mut layer_rect = placed.rect;
            let dl = if hud_ids.is_some_and(|ids| ids.dock == placed.id) {
                let (open_t, drawer_anim) = self.dock_for(output_id).map_or_else(
                    || (if dock_cfg.collapsed { 0.0 } else { 1.0 }, false),
                    |d| (d.drawer_open_progress(), d.is_drawer_animating()),
                );
                let drawer_frame = crate::dock::dock_drawer_frame(
                    dock_cfg.side,
                    dock_cfg.width,
                    logical_size,
                    placed.rect,
                    open_t,
                    drawer_anim && anim_enabled,
                );
                layer_rect = drawer_frame.rect();
                let dock_key =
                    self.wm.outputs.get(&output_id).map(|out| {
                        self.compute_dock_cache_key(out, output_id, &dock_cfg, layer_rect)
                    });
                let cached_hit = dock_cache_allowed.then_some(()).and_then(|()| {
                    let key = dock_key.as_ref()?;
                    let cached = self.outputs.get(&output_id)?.cached_dock.as_ref()?;
                    (cached.key == *key)
                        .then(|| (Arc::clone(&cached.draw_list), cached.scroll_bounds))
                });
                if let Some((cached_dl, scroll_bounds)) = cached_hit {
                    if let Some(out_state) = self.outputs.get_mut(&output_id) {
                        out_state.dock_scroll_bounds = scroll_bounds;
                    }
                    cached_dl
                } else {
                    let Some(out) = self.wm.outputs.get(&output_id) else {
                        continue;
                    };
                    let fleet_view = self.fleet.view();
                    let mut dock_model =
                        self.dock_sidebar_model_with_fleet(out, output_id, &dock_cfg, &fleet_view);
                    let (dl, scroll_bounds) = match drawer_frame {
                        crate::dock::DockDrawerFrame::CollapsedTab { rect, settling } => {
                            if !settling {
                                if let Some(dock) = self.dock_for_mut(output_id) {
                                    let _ = dock.snap_list_animations();
                                }
                            }
                            let dl = Arc::new(build_dock_collapsed_tab(
                                dock_cfg.side,
                                dock_model.notice.is_some(),
                                (rect.width, rect.height),
                                &self.live_config.theme,
                            ));
                            (dl, glyph_ui::DockListScrollBounds::default())
                        }
                        crate::dock::DockDrawerFrame::Sidebar { rect, .. } => {
                            if dock_active_tab == DockTab::Workspace {
                                if let Some(dock) = self.dock_for_mut(output_id) {
                                    dock.reconcile_list_animations(&mut dock_model, anim_enabled);
                                }
                            }
                            let (dl, bounds) = build_dock_sidebar_with_bounds(
                                &dock_model,
                                (rect.width, rect.height),
                                &self.live_config.theme,
                            );
                            if let Some(dock) = self.dock_for_mut(output_id) {
                                dock.sync_scroll_bounds(bounds);
                            }
                            (Arc::new(dl), bounds)
                        }
                    };
                    let dock_animating_after = self
                        .dock_for(output_id)
                        .is_some_and(crate::dock::DockController::is_animating);
                    if let Some(out_state) = self.outputs.get_mut(&output_id) {
                        out_state.dock_scroll_bounds = scroll_bounds;
                        out_state.cached_dock = if dock_cache_allowed && !dock_animating_after {
                            dock_key.map(|mut key| {
                                // Stamp post-clamp scroll offsets so shrinking a list does not
                                // cause a redundant cache miss on the next frame.
                                key.surface_scroll_bits =
                                    out_state.dock.surface_scroll_px().to_bits();
                                key.hidden_scroll_bits =
                                    out_state.dock.hidden_scroll_px().to_bits();
                                key.app_scroll_bits = out_state.dock.app_scroll_px().to_bits();
                                CachedDockDraw {
                                    key,
                                    draw_list: Arc::clone(&dl),
                                    scroll_bounds,
                                }
                            })
                        } else {
                            None
                        };
                    }
                    dl
                }
            } else if hud_ids.is_some_and(|ids| ids.minimap == placed.id) {
                let Some(out) = self.wm.outputs.get(&output_id) else {
                    continue;
                };
                let minimap_key = self.compute_minimap_cache_key(out, placed.rect);
                let cached_hit = self
                    .outputs
                    .get(&output_id)
                    .and_then(|o| o.cached_minimap.as_ref())
                    .filter(|c| c.key == minimap_key)
                    .map(|c| Arc::clone(&c.draw_list));
                if let Some(cached_dl) = cached_hit {
                    cached_dl
                } else {
                    let minimap_model = self.minimap_model(out);
                    let dl = Arc::new(self.ui_plugins.build_minimap(
                        &minimap_model,
                        (placed.rect.width, placed.rect.height),
                        &self.live_config.theme,
                    ));
                    if let Some(out_state) = self.outputs.get_mut(&output_id) {
                        out_state.cached_minimap = Some(CachedMinimapDraw {
                            key: minimap_key,
                            draw_list: Arc::clone(&dl),
                        });
                    }
                    dl
                }
            } else {
                Arc::new(UiDrawList::new(placed.rect.width, placed.rect.height))
            };
            built.push((placed.id, layer_rect, dl));
        }

        self.push_overlays(output_id, logical_size, frame_snapshot, &mut built);
        built
    }

    fn compute_minimap_cache_key(&self, out: &glyph_wm::Output, rect: Rect2D) -> MinimapCacheKey {
        let view_width = self.wm.layout_area(out.id).width.max(1.0);
        let mut h = DefaultHasher::new();
        out.workspaces.len().hash(&mut h);
        for &ws_id in &out.workspaces {
            ws_id.0.hash(&mut h);
            if let Some(ws) = self.wm.workspaces.get(&ws_id) {
                ws.name.hash(&mut h);
                (ws_id == out.active_workspace).hash(&mut h);
                ws.view_offset.to_bits().hash(&mut h);
                let hash_win = |h: &mut DefaultHasher, wid: WindowId| {
                    wid.0.hash(h);
                    if let Some(w) = self.wm.windows.get(&wid) {
                        w.local_rect.x.to_bits().hash(h);
                        w.local_rect.y.to_bits().hash(h);
                        w.local_rect.width.to_bits().hash(h);
                        w.local_rect.height.to_bits().hash(h);
                        w.flags.focused.hash(h);
                        w.flags.urgent.hash(h);
                    }
                };
                ws.layout.for_each_window(&mut |wid| hash_win(&mut h, wid));
                ws.floating.len().hash(&mut h);
                for &wid in &ws.floating {
                    hash_win(&mut h, wid);
                }
            }
        }
        MinimapCacheKey {
            rect_bits: [rect.width.to_bits(), rect.height.to_bits()],
            view_width_bits: view_width.to_bits(),
            config_gen: self.config_gen,
            plugin_gen: self.ui_plugins.plugin_gen(),
            wm_sig: h.finish(),
        }
    }

    pub(in crate::app) fn minimap_model(&self, out: &glyph_wm::Output) -> MinimapModel {
        let la = self.wm.layout_area(out.id);
        let view_width = la.width.max(1.0);
        let view_height = la.height.max(1.0);
        let workspaces: Vec<MinimapWorkspace> = out
            .workspaces
            .iter()
            .filter_map(|ws_id| {
                let ws = self.wm.workspaces.get(ws_id)?;
                let mut windows = Vec::new();
                let mut push_win = |wid: WindowId| {
                    if let Some(w) = self.wm.windows.get(&wid) {
                        if !w.visible {
                            return;
                        }
                        windows.push(MinimapWindow {
                            window_id: wid.0,
                            rect: [
                                w.local_rect.x,
                                w.local_rect.y,
                                w.local_rect.width,
                                w.local_rect.height,
                            ],
                            focused: w.flags.focused,
                            urgent: w.flags.urgent,
                            floating: w.flags.floating,
                        });
                    }
                };
                ws.layout.for_each_window(&mut push_win);
                for &wid in &ws.floating {
                    push_win(wid);
                }
                Some(MinimapWorkspace {
                    workspace_id: ws.id.0,
                    name: ws.name.clone(),
                    active: *ws_id == out.active_workspace,
                    view_offset: ws.view_offset,
                    view_width,
                    view_height,
                    grid_row: ws.grid_row,
                    grid_col: ws.grid_col,
                    windows,
                })
            })
            .collect();
        MinimapModel {
            workspaces,
            hovered_workspace: None,
        }
    }

    /// Top-of-stack overlays on the active output:
    /// PerfHud -> live UiTemplates -> floating Settings -> floating Guide -> floating File Viewer
    /// -> Command Palette -> context menu (topmost).
    fn push_overlays(
        &mut self,
        output_id: OutputId,
        logical_size: (f32, f32),
        frame_snapshot: Option<Arc<HostSnapshot>>,
        built: &mut Vec<(LayerSurfaceId, Rect2D, Arc<UiDrawList>)>,
    ) {
        let active_output = self.active_overlay_output();

        // Native `glyph-ui` PerfHud card (`Mod+F1` / `SetDebugOverlay { perf_hud: true }`).
        if self.debug_overlay.perf_hud && active_output == Some(output_id) {
            let inputs = self.build_inspect_inputs_readonly();
            let telemetry = self.build_inspect_telemetry();
            let perf_model = self.metrics.build_perf_hud_model(&inputs, &telemetry);
            let dl = Arc::new(self.ui_plugins.build_perf_hud(
                &perf_model,
                logical_size,
                &self.live_config.theme,
            ));
            if let Some(out) = self.outputs.get_mut(&output_id) {
                out.perf_hud = Some(Arc::clone(&dl));
            }
            built.push((
                self.perf_hud_layer,
                Rect2D::new(0.0, 0.0, logical_size.0, logical_size.1),
                dl,
            ));
        } else if let Some(out) = self.outputs.get_mut(&output_id) {
            out.perf_hud = None;
        }

        // Live declarative `UiTemplate` overlay cards (Tier 3a).
        let cards = self.render_live_templates(logical_size, active_output == Some(output_id));
        built.extend(
            cards
                .iter()
                .map(|c| (c.layer_id, c.rect, Arc::clone(&c.draw_list))),
        );
        if let Some(out) = self.outputs.get_mut(&output_id) {
            out.template_cards = cards;
        }

        // Sandboxed Relax live resident HUD cards (`glyph-live-api`, Phase 3c).
        let live_cards =
            self.render_live_hud_cards(active_output == Some(output_id), frame_snapshot);
        built.extend(
            live_cards
                .iter()
                .map(|c| (c.layer_id, c.rect, Arc::clone(&c.draw_list))),
        );
        if let Some(out) = self.outputs.get_mut(&output_id) {
            out.live_hud_cards = live_cards;
        }

        // Native floating two-pane Stage Settings window (`Mod+,`).
        if self.settings_open_on(output_id) {
            let (rect, dl) = self.settings.build_draw_list(
                logical_size,
                &self.live_config,
                &self.keybinds,
                &self.live_config.theme,
                self.config_path.as_deref(),
            );
            built.push((self.settings_layer, rect, Arc::new(dl)));
        }

        let font_aspect = self
            .compositor
            .as_ref()
            .and_then(|c| c.font())
            .map(|f| f.aspect);

        // Native floating Stage User Guide window (Command Palette: "Open User Guide").
        if self.guide_open_on(output_id) {
            if let Some(aspect) = font_aspect {
                self.guide.set_char_aspect(aspect);
            }
            let (rect, dl) = self
                .guide
                .build_draw_list(logical_size, &self.live_config.theme);
            built.push((self.guide_layer, rect, Arc::new(dl)));
        }

        // Native floating File / Markdown Viewer modal (`Ctrl`/`Cmd+Click` or `stagectl viewer`).
        if self.viewer_open_on(output_id) {
            if let Some(aspect) = font_aspect {
                self.viewer.set_char_aspect(aspect);
            }
            let (rect, dl) = self
                .viewer
                .build_draw_list(logical_size, &self.live_config.theme);
            built.push((self.viewer_layer, rect, Arc::new(dl)));
        }

        // Native Fleet Spawn Modal (`+Agent` / Command Palette: "Spawn Agent…").
        if self.spawn_modal_open_on(output_id) {
            let roster = self.fleet.roster();
            let (rect, dl) =
                self.spawn_modal
                    .build_draw_list(logical_size, &self.live_config.theme, &roster);
            built.push((self.spawn_modal_layer, rect, Arc::new(dl)));
        }

        // Command palette: topmost full-viewport modal overlay (soft scrim + top-anchored card).
        if self.palette_open_on(output_id) {
            let card_size = (
                self.live_config.palette.width,
                self.live_config.palette.height,
            );
            self.palette
                .sync_layout(logical_size, card_size, &self.live_config.theme);
            let model = self.palette.model();
            let dl = self
                .ui_plugins
                .build_palette(&model, logical_size, &self.live_config.theme);
            built.push((
                self.palette_layer,
                Rect2D::new(0.0, 0.0, logical_size.0, logical_size.1),
                Arc::new(dl),
            ));
        }

        // The right-click menu: at the pointer, on the output it was opened on.
        if let Some((lid, rect, dl)) = self.context_menu_overlay(output_id, logical_size) {
            built.push((lid, rect, Arc::new(dl)));
        }
    }
}
