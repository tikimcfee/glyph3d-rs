//! Screen-space HUD, unclipped popup overlay, and 3D window-slab ray hit-testing.

use std::sync::Arc;

use glam::Vec2;
use glyph_compose::StageCamera;
use glyph_ui::UiDrawList;
use glyph_wm::{
    HitTarget, LayerSurfaceId, OutputId, Ray3D, Rect2D, SurfaceId, Window, WindowId, WmState,
};

/// Screen-space HUD layer entry retained for pointer hit-testing ahead of the 3D scene.
#[derive(Clone, Debug)]
pub struct HudHitRegion {
    pub layer_id: LayerSurfaceId,
    pub rect: Rect2D,
    pub draw_list: Arc<UiDrawList>,
}

/// Active unclipped popup overlay region on a window's content plane (may extend past the window
/// slab bounds, e.g. dropdown or context menus overhanging an adjacent column or background).
#[derive(Clone, Copy, Debug)]
pub struct PopupHitRegion {
    pub window: WindowId,
    pub surface: SurfaceId,
    /// Popup bounds in parent window's content-local coordinates (Y-down, origin below titlebar).
    pub content_rect: Rect2D,
}

/// Active pointer hover owner tracked by [`PointerRouter`](super::PointerRouter).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum HoverOwner {
    HudLayer(LayerSurfaceId),
    WindowTitleBar(WindowId),
    WindowSurface(WindowId, SurfaceId),
}

pub(super) struct ResolvedHit {
    pub(super) owner: Option<HoverOwner>,
    pub(super) hud_hit_id: Option<String>,
    pub(super) local_pt: Option<Vec2>,
    pub(super) window_ray_hit: Option<(WindowId, Vec2)>,
}

/// Immutable ray-projection context shared by window-plane projection and popup hit-testing.
#[derive(Clone, Copy)]
pub(super) struct RayScene<'a> {
    pub(super) viewport: (f32, f32),
    pub(super) camera: &'a StageCamera,
    pub(super) wm: &'a WmState,
    pub(super) titlebar_height: f32,
}

impl<'a> RayScene<'a> {
    pub(super) fn new(
        viewport: (f32, f32),
        camera: &'a StageCamera,
        wm: &'a WmState,
        titlebar_height: f32,
    ) -> Self {
        Self {
            viewport,
            camera,
            wm,
            titlebar_height,
        }
    }

    fn project_ray_onto_window_content(&self, ray: Ray3D, win: &Window) -> Option<Vec2> {
        let local_origin = win.pose.inverse_transform_point(ray.origin);
        let local_dir = win.pose.inverse_transform_dir(ray.dir);
        if local_dir.z.abs() < 1e-6 {
            return None;
        }
        let t = -local_origin.z / local_dir.z;
        if t < 0.0 {
            return None;
        }
        let hit = local_origin + local_dir * t;
        let th = if win.flags.fullscreen {
            0.0
        } else {
            self.titlebar_height
        };
        Some(Vec2::new(hit.x, -hit.y - th))
    }

    /// Project a screen pixel onto `win_id`'s content plane (even outside its bounds during drag).
    pub(super) fn project_onto_window_content(
        &self,
        screen_px: Vec2,
        win_id: WindowId,
    ) -> Option<Vec2> {
        let win = self.wm.windows.get(&win_id)?;
        let ray = self.camera.screen_ray(screen_px, self.viewport);
        self.project_ray_onto_window_content(ray, win)
    }

    pub(super) fn hit_popup(
        &self,
        screen_px: Vec2,
        popups: &[PopupHitRegion],
    ) -> Option<(WindowId, SurfaceId, Vec2)> {
        let ray = self.camera.screen_ray(screen_px, self.viewport);
        for popup in popups.iter().rev() {
            let Some(win) = self.wm.windows.get(&popup.window) else {
                continue;
            };
            if !win.visible {
                continue;
            }
            let Some(content_local) = self.project_ray_onto_window_content(ray, win) else {
                continue;
            };
            if popup.content_rect.contains(content_local) {
                return Some((popup.window, popup.surface, content_local));
            }
        }
        None
    }
}

/// Complete scene snapshot for HUD-first, popup-second, 3D-slab-third pointer hit resolution.
#[derive(Clone, Copy)]
pub(super) struct HitTestScene<'a> {
    pub(super) output_id: OutputId,
    pub(super) ray_scene: RayScene<'a>,
    pub(super) hud_layers: &'a [HudHitRegion],
    pub(super) popups: &'a [PopupHitRegion],
}

impl HitTestScene<'_> {
    /// Resolve screen-space HUD layers first, then unclipped popup overlays (topmost first),
    /// then cast a 3D world ray into [`WmState::hit_test_ray`].
    pub(super) fn resolve_detailed(&self, screen_px: Vec2) -> ResolvedHit {
        // 1. HUD layers take priority in reverse draw order (topmost first).
        for hud in self.hud_layers.iter().rev() {
            if hud.rect.contains(screen_px) {
                let lx = screen_px.x - hud.rect.x;
                let ly = screen_px.y - hud.rect.y;
                let hit_box = hud.draw_list.hit_test(lx, ly).map(str::to_owned);
                return ResolvedHit {
                    owner: Some(HoverOwner::HudLayer(hud.layer_id)),
                    hud_hit_id: hit_box,
                    local_pt: Some(Vec2::new(lx, ly)),
                    window_ray_hit: None,
                };
            }
        }

        // 2. Unclipped popup overlays take priority over window slabs (topmost first) so overhanging
        // dropdowns and context menus stay hoverable and clickable outside their parent slab.
        if !self.popups.is_empty() {
            if let Some((win_id, surface, content_local)) =
                self.ray_scene.hit_popup(screen_px, self.popups)
            {
                return ResolvedHit {
                    owner: Some(HoverOwner::WindowSurface(win_id, surface)),
                    hud_hit_id: None,
                    local_pt: Some(content_local),
                    window_ray_hit: None,
                };
            }
        }

        // 3. Ray-plane intersection against 3D window slabs.
        let ray = self
            .ray_scene
            .camera
            .screen_ray(screen_px, self.ray_scene.viewport);
        let hit = self.ray_scene.wm.hit_test_ray(self.output_id, ray);
        match hit.target {
            HitTarget::Window(win_id) => {
                let Some(win) = self.ray_scene.wm.windows.get(&win_id) else {
                    return ResolvedHit {
                        owner: None,
                        hud_hit_id: None,
                        local_pt: None,
                        window_ray_hit: None,
                    };
                };
                let th = if win.flags.fullscreen {
                    0.0
                } else {
                    self.ray_scene.titlebar_height
                };
                let ray_hit = Some((win_id, hit.local_pos));
                if th > 0.0 && hit.local_pos.y < th {
                    ResolvedHit {
                        owner: Some(HoverOwner::WindowTitleBar(win_id)),
                        hud_hit_id: None,
                        local_pt: Some(hit.local_pos),
                        window_ray_hit: ray_hit,
                    }
                } else {
                    let content_local = Vec2::new(hit.local_pos.x, (hit.local_pos.y - th).max(0.0));
                    ResolvedHit {
                        owner: Some(HoverOwner::WindowSurface(win_id, win.surface)),
                        hud_hit_id: None,
                        local_pt: Some(content_local),
                        window_ray_hit: ray_hit,
                    }
                }
            }
            HitTarget::Layer(layer_id) => ResolvedHit {
                owner: Some(HoverOwner::HudLayer(layer_id)),
                hud_hit_id: None,
                local_pt: Some(hit.local_pos),
                window_ray_hit: None,
            },
            HitTarget::Chrome(win_id, _) => ResolvedHit {
                owner: Some(HoverOwner::WindowTitleBar(win_id)),
                hud_hit_id: None,
                local_pt: Some(hit.local_pos),
                window_ray_hit: Some((win_id, hit.local_pos)),
            },
            HitTarget::Empty => ResolvedHit {
                owner: None,
                hud_hit_id: None,
                local_pt: None,
                window_ray_hit: None,
            },
        }
    }
}

/// Hit-test active unclipped popup overlays at `screen_px` (topmost first). Used by `StageApp`
/// ahead of `DragController` so clicks/hovers on popups overhanging another window's titlebar or
/// resize border always go to the popup instead of starting a drag.
#[must_use]
pub fn hit_popup_region(
    screen_px: Vec2,
    viewport: (f32, f32),
    camera: &StageCamera,
    wm: &WmState,
    popups: &[PopupHitRegion],
    titlebar_height: f32,
) -> Option<(WindowId, SurfaceId, Vec2)> {
    RayScene::new(viewport, camera, wm, titlebar_height).hit_popup(screen_px, popups)
}

#[expect(
    clippy::too_many_arguments,
    reason = "pure hit-test helper matching router arguments without extra wrapper allocation"
)]
pub(crate) fn resolve_hit(
    output_id: OutputId,
    screen_px: Vec2,
    viewport: (f32, f32),
    camera: &StageCamera,
    wm: &WmState,
    hud_layers: &[HudHitRegion],
    popups: &[PopupHitRegion],
    titlebar_height: f32,
) -> (Option<HoverOwner>, Option<String>, Option<Vec2>) {
    let scene = HitTestScene {
        output_id,
        ray_scene: RayScene::new(viewport, camera, wm, titlebar_height),
        hud_layers,
        popups,
    };
    let hit = scene.resolve_detailed(screen_px);
    (hit.owner, hit.hud_hit_id, hit.local_pt)
}
