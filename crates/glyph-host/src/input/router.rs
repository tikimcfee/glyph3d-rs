//! Ray-plane pointer router guaranteeing HUD-first hit-testing, button drag capture, and
//! `PointerLeave` handoff across HUD layers, unclipped popups, and 3D window slabs.

use std::borrow::Borrow;
use std::collections::HashMap;

use glam::Vec2;
use glyph_compose::StageCamera;
use glyph_port::{Modifiers, MouseButton, SurfaceInput};
use glyph_ui::UiDrawList;
use glyph_wm::{OutputId, SurfaceId, WindowId, WmAction, WmState};

use super::commands::parse_hud_hit_action;
use super::hit_test::{
    HitTestScene, HoverOwner, HudHitRegion, PopupHitRegion, RayScene, ResolvedHit,
};

/// Result of routing one pointer motion event across HUD layers and 3D window slabs.
#[derive(Clone, Debug, PartialEq)]
pub struct PointerMotionResult {
    pub owner: Option<HoverOwner>,
    pub hud_hit_box: Option<String>,
    pub surface_events: Vec<(SurfaceId, SurfaceInput)>,
    /// Precomputed 3D window ray-hit `(window_id, slab_local_pos)` from the motion hit-test so
    /// callers (e.g. `DragController::hover_cursor_with_ray_hit`) never cast the same ray twice.
    pub window_ray_hit: Option<(WindowId, Vec2)>,
}

/// Result of routing one pointer button event.
#[derive(Clone, Debug, PartialEq)]
pub struct PointerButtonResult {
    pub focus_window: Option<WindowId>,
    pub wm_action: Option<WmAction>,
    /// Host-handled titlebar hit box (e.g. `zchat:<id>`, `zpop:<id>`, `zrestack:<id>`) that did
    /// not map directly to a single [`WmAction`].
    pub titlebar_hit_id: Option<(WindowId, String)>,
    pub surface_events: Vec<(SurfaceId, SurfaceInput)>,
}

/// Ray-plane pointer router guaranteeing HUD-first hit-testing, button drag capture,
/// and `PointerLeave` on handoff.
#[derive(Default)]
pub struct PointerRouter {
    hovered: Option<HoverOwner>,
    captured: Option<(WindowId, SurfaceId, MouseButton)>,
    last_local_pos: Vec2,
}

impl PointerRouter {
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    #[must_use]
    pub fn hovered(&self) -> Option<HoverOwner> {
        self.hovered
    }

    #[cfg(test)]
    pub(crate) fn set_hovered_for_test(&mut self, owner: Option<HoverOwner>) {
        self.hovered = owner;
    }

    /// Clear hover and capture state (e.g. when the OS cursor exits or the window blurs),
    /// emitting `PointerLeave` if a window surface previously owned hover or capture.
    pub fn clear_hover(&mut self) -> Option<(SurfaceId, SurfaceInput)> {
        let cap = self.captured.take();
        let prev = self.hovered.take();
        match prev {
            Some(HoverOwner::WindowSurface(_, sid)) => Some((sid, SurfaceInput::PointerLeave)),
            _ => cap.map(|(_, sid, _)| (sid, SurfaceInput::PointerLeave)),
        }
    }

    /// Clear hover or capture state if it belonged to a closed `window`.
    pub fn clear_window(&mut self, window: WindowId) {
        if self.captured.is_some_and(|(w, _, _)| w == window) {
            self.captured = None;
        }
        if matches!(
            self.hovered,
            Some(HoverOwner::WindowSurface(w, _) | HoverOwner::WindowTitleBar(w)) if w == window
        ) {
            self.hovered = None;
        }
    }

    fn transition_hover(
        &mut self,
        new_owner: Option<HoverOwner>,
        surface_events: &mut Vec<(SurfaceId, SurfaceInput)>,
    ) {
        if self.hovered != new_owner {
            if let Some(HoverOwner::WindowSurface(_, prev_sid)) = self.hovered {
                surface_events.push((prev_sid, SurfaceInput::PointerLeave));
            }
            self.hovered = new_owner;
        }
    }

    /// Routes pointer motion, hit-testing unclipped `popups` ahead of window slabs so
    /// popup menus overhanging a parent window remain hoverable.
    #[expect(
        clippy::too_many_arguments,
        reason = "pure pointer router takes immutable output/camera/wm/hud/popup inputs for deterministic testing"
    )]
    pub fn route_motion_with_popups(
        &mut self,
        output_id: OutputId,
        screen_px: Vec2,
        viewport: (f32, f32),
        camera: &StageCamera,
        wm: &WmState,
        hud_layers: &[HudHitRegion],
        popups: &[PopupHitRegion],
        titlebar_height: f32,
        mods: Modifiers,
    ) -> PointerMotionResult {
        let ray_scene = RayScene::new(viewport, camera, wm, titlebar_height);
        if let Some((cap_win, cap_sid, _)) = self.captured {
            let local = ray_scene
                .project_onto_window_content(screen_px, cap_win)
                .unwrap_or(self.last_local_pos);
            self.last_local_pos = local;
            return PointerMotionResult {
                owner: Some(HoverOwner::WindowSurface(cap_win, cap_sid)),
                hud_hit_box: None,
                surface_events: vec![(
                    cap_sid,
                    SurfaceInput::PointerMotion {
                        x: local.x,
                        y: local.y,
                        mods,
                    },
                )],
                window_ray_hit: None,
            };
        }

        let scene = HitTestScene {
            output_id,
            ray_scene,
            hud_layers,
            popups,
        };
        let mut surface_events = Vec::new();
        let ResolvedHit {
            owner: new_owner,
            hud_hit_id: hud_hit_box,
            local_pt: local_for_surface,
            window_ray_hit,
        } = scene.resolve_detailed(screen_px);

        self.transition_hover(new_owner, &mut surface_events);

        if let (Some(HoverOwner::WindowSurface(_, sid)), Some(local)) =
            (new_owner, local_for_surface)
        {
            self.last_local_pos = local;
            surface_events.push((
                sid,
                SurfaceInput::PointerMotion {
                    x: local.x,
                    y: local.y,
                    mods,
                },
            ));
        }

        PointerMotionResult {
            owner: new_owner,
            hud_hit_box,
            surface_events,
            window_ray_hit,
        }
    }

    /// Routes a button press or release, hit-testing unclipped `popups` ahead of window slabs.
    #[expect(
        clippy::too_many_arguments,
        reason = "pure pointer router takes immutable output/camera/wm/hud/popup inputs for deterministic testing"
    )]
    pub fn route_button_with_popups<D: Borrow<UiDrawList>>(
        &mut self,
        output_id: OutputId,
        screen_px: Vec2,
        viewport: (f32, f32),
        camera: &StageCamera,
        wm: &WmState,
        hud_layers: &[HudHitRegion],
        popups: &[PopupHitRegion],
        title_bars: &HashMap<WindowId, D>,
        titlebar_height: f32,
        button: MouseButton,
        pressed: bool,
        mods: Modifiers,
    ) -> PointerButtonResult {
        let ray_scene = RayScene::new(viewport, camera, wm, titlebar_height);
        let scene = HitTestScene {
            output_id,
            ray_scene,
            hud_layers,
            popups,
        };
        let mut surface_events = Vec::new();

        // Release goes to the captured drag surface first so press/release always pair cleanly.
        if !pressed {
            if let Some((cap_win, cap_sid, cap_btn)) = self.captured {
                if cap_btn == button {
                    self.captured = None;
                    let local = ray_scene
                        .project_onto_window_content(screen_px, cap_win)
                        .unwrap_or(self.last_local_pos);
                    self.last_local_pos = local;
                    surface_events.push((
                        cap_sid,
                        SurfaceInput::PointerButton {
                            button,
                            pressed: false,
                            x: local.x,
                            y: local.y,
                            mods,
                        },
                    ));
                    let new_owner = scene.resolve_detailed(screen_px).owner;
                    if new_owner != Some(HoverOwner::WindowSurface(cap_win, cap_sid)) {
                        surface_events.push((cap_sid, SurfaceInput::PointerLeave));
                        self.hovered = new_owner;
                    }
                    return PointerButtonResult {
                        focus_window: None,
                        wm_action: None,
                        titlebar_hit_id: None,
                        surface_events,
                    };
                }
            }
        }

        let ResolvedHit {
            owner: new_owner,
            hud_hit_id: hud_hit_box,
            local_pt: local_opt,
            ..
        } = scene.resolve_detailed(screen_px);

        self.transition_hover(new_owner, &mut surface_events);

        match new_owner {
            Some(HoverOwner::HudLayer(_)) => {
                let wm_action = if pressed && button == MouseButton::Left {
                    hud_hit_box.as_deref().and_then(parse_hud_hit_action)
                } else {
                    None
                };
                PointerButtonResult {
                    focus_window: None,
                    wm_action,
                    titlebar_hit_id: None,
                    surface_events,
                }
            }
            Some(HoverOwner::WindowTitleBar(win_id)) => {
                let mut wm_action = None;
                let mut titlebar_hit_id = None;
                let mut focus_window = None;
                if pressed && button == MouseButton::Left {
                    if let Some(local) = local_opt {
                        if let Some(hit_id) = title_bars
                            .get(&win_id)
                            .and_then(|dl| dl.borrow().hit_test(local.x, local.y))
                        {
                            wm_action = parse_hud_hit_action(hit_id);
                            if wm_action.is_none()
                                && (hit_id.starts_with(glyph_ui::TITLEBAR_ZCHAT_HIT_PREFIX)
                                    || hit_id.starts_with(glyph_ui::TITLEBAR_ZPOP_HIT_PREFIX)
                                    || hit_id.starts_with(glyph_ui::TITLEBAR_ZRESTACK_HIT_PREFIX))
                            {
                                titlebar_hit_id = Some((win_id, hit_id.to_owned()));
                            }
                        }
                    }
                    if wm_action.is_none() && titlebar_hit_id.is_none() {
                        focus_window = Some(win_id);
                    }
                }
                PointerButtonResult {
                    focus_window,
                    wm_action,
                    titlebar_hit_id,
                    surface_events,
                }
            }
            Some(HoverOwner::WindowSurface(win_id, sid)) => {
                let local = local_opt.unwrap_or(self.last_local_pos);
                self.last_local_pos = local;
                if pressed && self.captured.is_none() {
                    self.captured = Some((win_id, sid, button));
                }
                surface_events.push((
                    sid,
                    SurfaceInput::PointerButton {
                        button,
                        pressed,
                        x: local.x,
                        y: local.y,
                        mods,
                    },
                ));
                PointerButtonResult {
                    focus_window: pressed.then_some(win_id),
                    wm_action: None,
                    titlebar_hit_id: None,
                    surface_events,
                }
            }
            None => PointerButtonResult {
                focus_window: None,
                wm_action: None,
                titlebar_hit_id: None,
                surface_events,
            },
        }
    }

    /// Route a scroll wheel delta at logical `screen_px` to the surface under the cursor,
    /// hit-testing unclipped `popups` ahead of window slabs.
    #[expect(
        clippy::too_many_arguments,
        reason = "pure scroll router takes immutable output/camera/wm/hud/popup inputs for deterministic testing"
    )]
    pub fn route_scroll_with_popups(
        &mut self,
        output_id: OutputId,
        screen_px: Vec2,
        viewport: (f32, f32),
        camera: &StageCamera,
        wm: &WmState,
        hud_layers: &[HudHitRegion],
        popups: &[PopupHitRegion],
        titlebar_height: f32,
        dx: f32,
        dy: f32,
        mods: Modifiers,
    ) -> Option<(SurfaceId, SurfaceInput)> {
        let scene = HitTestScene {
            output_id,
            ray_scene: RayScene::new(viewport, camera, wm, titlebar_height),
            hud_layers,
            popups,
        };
        let ResolvedHit {
            owner,
            local_pt: local_opt,
            ..
        } = scene.resolve_detailed(screen_px);
        match owner {
            Some(HoverOwner::WindowSurface(_, sid)) => {
                let local = local_opt.unwrap_or(self.last_local_pos);
                Some((
                    sid,
                    SurfaceInput::Scroll {
                        dx,
                        dy,
                        x: local.x,
                        y: local.y,
                        mods,
                    },
                ))
            }
            _ => None,
        }
    }

    /// Project logical `screen_px` onto `window`'s content coordinates without mutating hover or
    /// drag state (used for direct forwarding to an input-captured desktop stream).
    #[must_use]
    pub fn project_onto_window_content(
        &self,
        screen_px: Vec2,
        viewport: (f32, f32),
        camera: &StageCamera,
        wm: &WmState,
        titlebar_height: f32,
        window: WindowId,
    ) -> Option<Vec2> {
        RayScene::new(viewport, camera, wm, titlebar_height)
            .project_onto_window_content(screen_px, window)
    }

    /// Whether logical `screen_px` resolves directly onto `(window, surface)`'s body (not a
    /// HUD layer, popup, title bar, or another window).
    #[must_use]
    #[expect(
        clippy::too_many_arguments,
        reason = "pure hit-test helper shares the exact immutable inputs of route_button_with_popups"
    )]
    pub fn is_over_window_surface(
        &self,
        output_id: OutputId,
        screen_px: Vec2,
        viewport: (f32, f32),
        camera: &StageCamera,
        wm: &WmState,
        hud_layers: &[HudHitRegion],
        popups: &[PopupHitRegion],
        titlebar_height: f32,
        window: WindowId,
        surface: SurfaceId,
    ) -> bool {
        let scene = HitTestScene {
            output_id,
            ray_scene: RayScene::new(viewport, camera, wm, titlebar_height),
            hud_layers,
            popups,
        };
        scene.resolve_detailed(screen_px).owner == Some(HoverOwner::WindowSurface(window, surface))
    }
}
