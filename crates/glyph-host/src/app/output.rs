//! What Stage keeps for one output (OS window) beside its screen: one [`OutputState`] per
//! output, dropped whole when the output closes.

use std::collections::HashMap;
use std::sync::Arc;
use std::time::Instant;

use glyph_compose::SceneDump;
use glyph_ui::{DockListScrollBounds, DockSide, DockTab, UiDrawList};
use glyph_wm::{
    CameraProjection, LayerSurfaceId, OutputId, Rect2D, WindowId, WmAction, WorkspaceId,
};
use winit::window::CursorIcon;

use super::hud::OutputHudIds;
use super::templates::RenderedTemplate;
use super::StageApp;
use crate::dock::{DockController, DockGroupSort};
use crate::input::HudHitRegion;

/// Complete equality key for caching one output's Dock sidebar `Arc<UiDrawList>`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct DockCacheKey {
    pub(super) rect_bits: [u32; 2],
    pub(super) collapsed: bool,
    pub(super) side: DockSide,
    pub(super) minimap_visible: bool,
    pub(super) show_hidden_terminals: bool,
    pub(super) group_sort: DockGroupSort,
    pub(super) row_style: glyph_ui::DockRowStyle,
    pub(super) hovered: Option<String>,
    pub(super) active_tab: DockTab,
    pub(super) moving: bool,
    pub(super) resizing: bool,
    pub(super) surface_scroll_bits: u32,
    pub(super) hidden_scroll_bits: u32,
    pub(super) app_scroll_bits: u32,
    pub(super) settings_open: bool,
    pub(super) overview: bool,
    pub(super) fit_all_overview: bool,
    pub(super) projection: CameraProjection,
    pub(super) focused_window: Option<WindowId>,
    pub(super) terms_snapshot_ver: u64,
    pub(super) fleet_gen: u64,
    pub(super) fleet_enabled: bool,
    pub(super) config_gen: u64,
    pub(super) plugin_gen: u64,
    pub(super) traffic_light_inset_bits: u32,
    pub(super) notice_sig: Option<(String, [u32; 4])>,
    pub(super) wm_and_dock_sig: u64,
}

/// Cached Dock sidebar output: shared `Arc<UiDrawList>` plus pixel scroll bounds.
#[derive(Clone, Debug)]
pub(super) struct CachedDockDraw {
    pub(super) key: DockCacheKey,
    pub(super) draw_list: Arc<UiDrawList>,
    pub(super) scroll_bounds: DockListScrollBounds,
}

/// Complete equality key for caching one output's Minimap `Arc<UiDrawList>`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct MinimapCacheKey {
    pub(super) rect_bits: [u32; 2],
    pub(super) view_width_bits: u32,
    pub(super) view_height_bits: u32,
    pub(super) hovered_workspace: Option<u64>,
    pub(super) config_gen: u64,
    pub(super) plugin_gen: u64,
    pub(super) wm_sig: u64,
}

/// Cached Minimap output.
#[derive(Clone, Debug)]
pub(super) struct CachedMinimapDraw {
    pub(super) key: MinimapCacheKey,
    pub(super) draw_list: Arc<UiDrawList>,
}

/// One rendered live guest HUD card cached on an output for pointer hit-testing.
#[derive(Clone, Debug)]
pub(super) struct RenderedLiveHudCard {
    pub(super) name: String,
    pub(super) layer_id: LayerSurfaceId,
    pub(super) rect: Rect2D,
    pub(super) draw_list: Arc<UiDrawList>,
}

/// One output's HUD, hit-testing, pacing and camera state.
pub(super) struct OutputState {
    pub(super) hud: OutputHudIds,
    /// Per-output dock sidebar controller (config, active tab, smooth scroll, folds, drag).
    pub(super) dock: DockController,
    /// Explicit flag recording whether this output has its own secondary dock override (set only
    /// when a secondary output commits a dock change or restores a saved `dock: Some(...)`
    /// override). Never inferred from equality against `live_config.dock`, so primary dock edits
    /// never detach untouched secondaries and Settings reloads never clobber customized ones.
    pub(super) dock_customized: bool,
    /// Last observed logical outer position `(x, y)` of this OS window for persistence.
    pub(super) outer_position: Option<(i32, i32)>,
    /// HUD layers drawn last frame, for pointer hit-testing ahead of the 3D scene.
    pub(super) hit_regions: Vec<HudHitRegion>,
    /// Every HUD layer of the newest frame in draw order (the last is on top), modal overlays
    /// and cards included: the element table (`app/elements.rs`), never pointer routing.
    pub(super) frame_layers: Vec<HudHitRegion>,
    /// The title bars of the windows the newest frame drew, in draw order.
    pub(super) frame_title_bars: Vec<super::elements::FrameTitleBar>,
    /// The perf HUD card drawn last frame, when it is shown here.
    pub(super) perf_hud: Option<Arc<UiDrawList>>,
    /// The calm empty-viewport visual cue drawn last frame, when the active viewport is empty.
    pub(super) empty_viewport_cue: Option<(Rect2D, Arc<UiDrawList>)>,
    /// Cached Dock sidebar draw list when inputs are unchanged across frames.
    pub(super) cached_dock: Option<CachedDockDraw>,
    /// Cached Minimap draw list when inputs are unchanged across frames.
    pub(super) cached_minimap: Option<CachedMinimapDraw>,
    /// Workspace currently hovered in this output's 2D spatial minimap (for cell highlight).
    pub(super) minimap_hovered_ws: Option<WorkspaceId>,
    /// Empty workspace slot currently hovered in Overview or 3D mode (for slot glow & click).
    pub(super) overview_hovered_empty_ws: Option<WorkspaceId>,
    /// Animated fade-in opacity (`0.0..=1.0`) for the active empty-viewport content-boundary cue.
    pub(super) empty_cue_opacity: f32,
    /// Workspace currently driving [`Self::empty_cue_opacity`] so entering a new empty viewport
    /// resets and fades in cleanly from `0.0`.
    pub(super) empty_cue_workspace: Option<WorkspaceId>,
    /// Template cards drawn last frame.
    pub(super) template_cards: Vec<RenderedTemplate>,
    /// Live guest HUD cards drawn last frame.
    pub(super) live_hud_cards: Vec<RenderedLiveHudCard>,
    /// The next frame here was caused by a probe, so it must not schedule another.
    pub(super) probe_redraw_pending: bool,
    pub(super) scene_dump: Option<SceneDump>,
    pub(super) last_frame_at: Option<Instant>,
    /// Monotonic timestamp of the last render-time per-output animation step on this output
    /// (`None` when idle so the opening frame of a new animation seeds cleanly with <= 1 refresh).
    pub(super) last_anim_step: Option<Instant>,
    /// The last frame here came straight after another (no idle wait between).
    pub(super) continuous_frame: bool,
    pub(super) cursor: Option<CursorIcon>,
    /// `(host, hash)` of the active remote `CustomCursor` when hovering a `desk://` stream (`hash == 0` = hidden, `m7`).
    pub(super) custom_cursor_hash: Option<(String, u64)>,
    /// True when the OS cursor is hidden over a remote desktop pane whose remote cursor is hidden.
    pub(super) cursor_hidden: bool,
    /// Pixel scroll bounds for all three scrollable lists inside the dock sidebar.
    pub(super) dock_scroll_bounds: DockListScrollBounds,
    /// The user turned or zoomed the 3D camera here (`Alt+drag` / `Alt+scroll`), so animation
    /// keeps that angle until `Mod+0` or leaving 3D.
    pub(super) user_orbited_3d: bool,
    /// Per-output Rex-style terminal cursor comet-trail spring tracker (`0 Hz` at rest).
    pub(super) cursor_trail: crate::cursor_trail::CursorTrailController,
}

impl OutputState {
    #[cfg(test)]
    pub(super) fn new(hud: OutputHudIds) -> Self {
        Self::with_dock(hud, DockController::default())
    }

    pub(super) fn with_dock(hud: OutputHudIds, dock: DockController) -> Self {
        Self {
            hud,
            dock,
            dock_customized: false,
            outer_position: None,
            hit_regions: Vec::new(),
            frame_layers: Vec::new(),
            frame_title_bars: Vec::new(),
            perf_hud: None,
            empty_viewport_cue: None,
            cached_dock: None,
            cached_minimap: None,
            minimap_hovered_ws: None,
            overview_hovered_empty_ws: None,
            empty_cue_opacity: 0.0,
            empty_cue_workspace: None,
            template_cards: Vec::new(),
            live_hud_cards: Vec::new(),
            probe_redraw_pending: false,
            scene_dump: None,
            last_frame_at: None,
            last_anim_step: None,
            continuous_frame: false,
            cursor: None,
            custom_cursor_hash: None,
            cursor_hidden: false,
            dock_scroll_bounds: DockListScrollBounds::default(),
            user_orbited_3d: false,
            cursor_trail: crate::cursor_trail::CursorTrailController::new(),
        }
    }

    /// The dock's hit region drawn last frame.
    pub(super) fn dock_region(&self) -> Option<&HudHitRegion> {
        self.hit_regions
            .iter()
            .find(|r| r.layer_id == self.hud.dock)
    }
}

/// The HUD regions drawn last frame on `output_id` (none for an unknown output).
pub(super) fn hit_regions(
    outputs: &HashMap<OutputId, OutputState>,
    output_id: OutputId,
) -> &[HudHitRegion] {
    outputs
        .get(&output_id)
        .map_or(&[], |o| o.hit_regions.as_slice())
}

impl StageApp {
    pub(super) fn user_orbited_3d(&self, output_id: OutputId) -> bool {
        self.outputs
            .get(&output_id)
            .is_some_and(|o| o.user_orbited_3d)
    }

    /// Forgets every manual 3D camera adjustment.
    pub(super) fn clear_user_orbits(&mut self) {
        for out in self.outputs.values_mut() {
            out.user_orbited_3d = false;
        }
    }

    /// Drops everything Stage held for a closed output and removes it from the WM.
    pub(super) fn forget_output(&mut self, closed: OutputId) {
        self.outputs.remove(&closed);
        let expired_ghosts = self.closing_ghosts.clear_output(closed);
        if let Some(comp) = self.compositor.as_mut() {
            for gid in expired_ghosts {
                comp.forget_window(gid);
            }
        }
        self.metrics.remove_output(closed);
        if self.app_os_focused_output == Some(closed) {
            self.app_os_focused_output = None;
        }
        if self.pointer_output == Some(closed) {
            self.pointer_output = None;
            self.leave_hover();
        }
        if self
            .hovered_link
            .as_ref()
            .is_some_and(|h| h.output_id == closed)
        {
            self.clear_hovered_terminal_link();
        }
        if self.alt_orbit_drag.is_some_and(|(o, _)| o == closed) {
            self.alt_orbit_drag = None;
        }
        if self.drag.active_output() == Some(closed) {
            let _ = self.cancel_window_drag();
        }
        if self.modal_outputs.palette == Some(closed) {
            self.close_palette();
        }
        if self.modal_outputs.settings == Some(closed) {
            self.settings.close();
            self.modal_outputs.settings = None;
        }
        if self.modal_outputs.guide == Some(closed) {
            let _ = self.guide.set_open(false, None);
            self.modal_outputs.guide = None;
        }
        if self.modal_outputs.viewer == Some(closed) {
            self.viewer.close();
            self.modal_outputs.viewer = None;
        }
        if self.modal_outputs.spawn_modal == Some(closed) {
            self.spawn_modal.close();
            self.modal_outputs.spawn_modal = None;
            self.spawn_modal_pointer_captured = false;
        }
        if self.context_menu.output() == Some(closed) {
            self.context_capture = None;
            self.close_context_menu();
        }
        self.wm.dispatch(WmAction::RemoveOutput(closed));
        self.sync_provider_output_state();
        self.sync_cameras_all();
    }
}

#[cfg(test)]
mod tests {
    use glam::Vec2;
    use glyph_wm::{LayerSurfaceId, Rect2D};

    use super::*;
    use crate::app::control::tests::{private_dir, test_app};

    fn dirty(hud: OutputHudIds) -> OutputState {
        let draws = Arc::new(UiDrawList::new(10.0, 10.0));
        OutputState {
            hud,
            dock: DockController::default(),
            dock_customized: false,
            outer_position: Some((120, 80)),
            hit_regions: vec![HudHitRegion {
                layer_id: hud.dock,
                rect: Rect2D::new(0.0, 0.0, 10.0, 10.0),
                draw_list: Arc::clone(&draws),
            }],
            frame_layers: vec![HudHitRegion {
                layer_id: hud.dock,
                rect: Rect2D::new(0.0, 0.0, 10.0, 10.0),
                draw_list: Arc::clone(&draws),
            }],
            frame_title_bars: vec![crate::app::elements::FrameTitleBar {
                window: glyph_wm::WindowId(3),
                draw_list: Arc::clone(&draws),
            }],
            perf_hud: Some(Arc::clone(&draws)),
            empty_viewport_cue: None,
            cached_dock: None,
            cached_minimap: None,
            minimap_hovered_ws: None,
            overview_hovered_empty_ws: None,
            empty_cue_opacity: 0.0,
            empty_cue_workspace: None,
            template_cards: vec![RenderedTemplate {
                id: "t".into(),
                layer_id: LayerSurfaceId(9),
                rect: Rect2D::new(0.0, 0.0, 10.0, 10.0),
                draw_list: draws,
            }],
            live_hud_cards: Vec::new(),
            probe_redraw_pending: true,
            scene_dump: None,
            last_frame_at: Some(Instant::now()),
            last_anim_step: None,
            continuous_frame: true,
            cursor: Some(CursorIcon::Grab),
            custom_cursor_hash: None,
            cursor_hidden: false,
            dock_scroll_bounds: DockListScrollBounds {
                open_surfaces: glyph_ui::DockViewportBounds {
                    content_height: 400.0,
                    viewport_height: 200.0,
                },
                hidden_terminals: glyph_ui::DockViewportBounds {
                    content_height: 300.0,
                    viewport_height: 100.0,
                },
                live_apps: glyph_ui::DockViewportBounds {
                    content_height: 500.0,
                    viewport_height: 300.0,
                },
            },
            user_orbited_3d: true,
            cursor_trail: crate::cursor_trail::CursorTrailController::new(),
        }
    }

    #[test]
    fn closing_an_output_drops_all_it_held_and_a_new_one_starts_clean() {
        let dir = private_dir("output-close");
        let mut app = test_app(&dir.0);
        let out = *app
            .wm
            .outputs
            .keys()
            .next()
            .expect("test_app has one output");
        let hud = OutputHudIds {
            dock: LayerSurfaceId(7),
            minimap: LayerSurfaceId(8),
        };
        app.outputs.insert(out, dirty(hud));
        app.pointer_output = Some(out);
        app.alt_orbit_drag = Some((out, Vec2::ZERO));
        assert!(app.user_orbited_3d(out) && !hit_regions(&app.outputs, out).is_empty());

        app.forget_output(out);
        assert!(app.outputs.is_empty());
        assert_eq!(app.pointer_output, None);
        assert_eq!(app.alt_orbit_drag, None);
        assert!(!app.wm.outputs.contains_key(&out));
        assert!(!app.user_orbited_3d(out) && hit_regions(&app.outputs, out).is_empty());

        // A new output (which gets a new id) starts from nothing.
        let (next, _) = app.wm.add_output("again", (1280.0, 800.0), 1.0);
        assert_ne!(next, out);
        app.outputs.insert(next, OutputState::new(hud));
        let fresh = &app.outputs[&next];
        assert!(
            fresh.hit_regions.is_empty()
                && fresh.frame_layers.is_empty()
                && fresh.frame_title_bars.is_empty()
                && fresh.template_cards.is_empty()
                && fresh.live_hud_cards.is_empty()
        );
        assert!(
            fresh.perf_hud.is_none() && fresh.cursor.is_none() && fresh.last_frame_at.is_none()
        );
        assert!(!fresh.probe_redraw_pending && !fresh.continuous_frame && !fresh.user_orbited_3d);
        assert_eq!(fresh.dock_scroll_bounds, DockListScrollBounds::default());
    }
}
