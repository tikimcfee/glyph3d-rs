//! What Stage keeps for one output (OS window) beside its screen: one [`OutputState`] per
//! output, dropped whole when the output closes.

use std::collections::HashMap;
use std::time::Instant;

use glyph_compose::SceneDump;
use glyph_ui::UiDrawList;
use glyph_wm::{LayerSurfaceId, OutputId, Rect2D, WmAction, WorkspaceId};
use winit::window::CursorIcon;

use super::hud::OutputHudIds;
use super::templates::RenderedTemplate;
use super::StageApp;
use crate::input::HudHitRegion;

/// One rendered live guest HUD card cached on an output for pointer hit-testing.
#[derive(Clone, Debug)]
pub(super) struct RenderedLiveHudCard {
    pub(super) name: String,
    pub(super) layer_id: LayerSurfaceId,
    pub(super) rect: Rect2D,
    pub(super) draw_list: UiDrawList,
}

/// One output's HUD, hit-testing, pacing and camera state.
pub(super) struct OutputState {
    pub(super) hud: OutputHudIds,
    /// HUD layers drawn last frame, for pointer hit-testing ahead of the 3D scene.
    pub(super) hit_regions: Vec<HudHitRegion>,
    /// The perf HUD card drawn last frame, when it is shown here.
    pub(super) perf_hud: Option<UiDrawList>,
    /// The calm empty-viewport visual cue drawn last frame, when the active viewport is empty.
    pub(super) empty_viewport_cue: Option<(Rect2D, UiDrawList)>,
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
    /// The last frame here came straight after another (no idle wait between).
    pub(super) continuous_frame: bool,
    pub(super) cursor: Option<CursorIcon>,
    /// `(total, fit)` open surfaces in the dock, for wheel scrolling.
    pub(super) dock_surface_bounds: (usize, usize),
    /// `(total, fit)` hidden terminals in the dock, for wheel scrolling.
    pub(super) dock_hidden_bounds: (usize, usize),
    /// `(total, fit)` resident live apps in the dock `Apps` tab, for wheel scrolling.
    pub(super) dock_app_bounds: (usize, usize),
    /// The user turned or zoomed the 3D camera here (`Alt+drag` / `Alt+scroll`), so animation
    /// keeps that angle until `Mod+0` or leaving 3D.
    pub(super) user_orbited_3d: bool,
}

impl OutputState {
    pub(super) fn new(hud: OutputHudIds) -> Self {
        Self {
            hud,
            hit_regions: Vec::new(),
            perf_hud: None,
            empty_viewport_cue: None,
            empty_cue_opacity: 0.0,
            empty_cue_workspace: None,
            template_cards: Vec::new(),
            live_hud_cards: Vec::new(),
            probe_redraw_pending: false,
            scene_dump: None,
            last_frame_at: None,
            continuous_frame: false,
            cursor: None,
            dock_surface_bounds: (0, 0),
            dock_hidden_bounds: (0, 0),
            dock_app_bounds: (0, 0),
            user_orbited_3d: false,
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
        self.metrics.remove_output(closed);
        let (_, dock_committed) = self.dock.clear_output(closed);
        if dock_committed {
            self.commit_dock_config();
        }
        if self.pointer_output == Some(closed) {
            self.pointer_output = None;
        }
        if self.alt_orbit_drag.is_some_and(|(o, _)| o == closed) {
            self.alt_orbit_drag = None;
        }
        self.drag.cancel();
        self.settings.on_blur();
        self.guide.on_blur();
        self.wm.dispatch(WmAction::RemoveOutput(closed));
    }
}

#[cfg(test)]
mod tests {
    use glam::Vec2;
    use glyph_wm::{LayerSurfaceId, Rect2D};

    use super::*;
    use crate::app::control::tests::{private_dir, test_app};

    fn dirty(hud: OutputHudIds) -> OutputState {
        let draws = UiDrawList::new(10.0, 10.0);
        OutputState {
            hud,
            hit_regions: vec![HudHitRegion {
                layer_id: hud.dock,
                rect: Rect2D::new(0.0, 0.0, 10.0, 10.0),
                draw_list: draws.clone(),
            }],
            perf_hud: Some(draws.clone()),
            empty_viewport_cue: None,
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
            continuous_frame: true,
            cursor: Some(CursorIcon::Grab),
            dock_surface_bounds: (4, 2),
            dock_hidden_bounds: (3, 1),
            dock_app_bounds: (5, 3),
            user_orbited_3d: true,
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
                && fresh.template_cards.is_empty()
                && fresh.live_hud_cards.is_empty()
        );
        assert!(
            fresh.perf_hud.is_none() && fresh.cursor.is_none() && fresh.last_frame_at.is_none()
        );
        assert!(!fresh.probe_redraw_pending && !fresh.continuous_frame && !fresh.user_orbited_3d);
        assert_eq!(
            (
                fresh.dock_surface_bounds,
                fresh.dock_hidden_bounds,
                fresh.dock_app_bounds
            ),
            ((0, 0), (0, 0), (0, 0))
        );
    }
}
