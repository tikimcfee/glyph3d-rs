//! Hover cursor queries, mouse press dispatch, and client-initiated CSD move/resize handling.

use std::borrow::Borrow;
use std::collections::HashMap;
use std::time::Instant;

use glam::Vec2;
use glyph_compose::StageCamera;
use glyph_port::{Modifiers, MouseButton};
use glyph_ui::UiDrawList;
use glyph_wm::{GutterOrientation, HitTarget, OutputId, WindowId, WmAction, WmState};

use super::geometry::{
    edge_at_local, edge_for_mod_right_press, hits_hud, is_titlebar_button, is_titlebar_drag_handle,
    ray_on_z_plane, FloatingHit, PointerContext,
};
use super::types::{gutter_cursor, DragCursorHint, DragEvent, DragState, GutterClick, ResizeEdge};
use super::DragController;
use crate::input::{wm_chord_held, HudHitRegion};
use crate::StageModKey;

/// Borrowed HUD and titlebar chrome inputs shared by hover and press hit-testing.
struct SurfaceDecorations<'a, D> {
    hud_layers: &'a [HudHitRegion],
    title_bars: &'a HashMap<WindowId, D>,
    titlebar_height: f32,
}

impl DragController {
    /// Cursor icon hint for hovering at `screen_px` (reflects active drag state or hovered
    /// floating resize borders / window titlebars).
    #[cfg(test)]
    #[expect(
        clippy::too_many_arguments,
        reason = "pure drag controller takes immutable output/camera/wm/hud inputs for deterministic testing"
    )]
    #[must_use]
    pub fn hover_cursor<D: Borrow<UiDrawList>>(
        &self,
        output_id: OutputId,
        screen_px: Vec2,
        viewport: (f32, f32),
        camera: &StageCamera,
        wm: &WmState,
        hud_layers: &[HudHitRegion],
        title_bars: &HashMap<WindowId, D>,
        titlebar_height: f32,
    ) -> DragCursorHint {
        self.hover_cursor_inner(
            PointerContext::new(output_id, screen_px, viewport, camera, wm),
            &SurfaceDecorations {
                hud_layers,
                title_bars,
                titlebar_height,
            },
            None,
        )
    }

    /// Same as [`Self::hover_cursor`] reusing a precomputed 3D window ray hit from
    /// `PointerRouter::route_motion_with_popups` so pointer motion casts at most one WM ray.
    #[expect(
        clippy::too_many_arguments,
        reason = "pure hover query takes immutable camera/wm/hud/titlebar state plus precomputed ray hit"
    )]
    #[must_use]
    pub fn hover_cursor_with_ray_hit<D: Borrow<UiDrawList>>(
        &self,
        output_id: OutputId,
        screen_px: Vec2,
        viewport: (f32, f32),
        camera: &StageCamera,
        wm: &WmState,
        hud_layers: &[HudHitRegion],
        title_bars: &HashMap<WindowId, D>,
        titlebar_height: f32,
        precomputed_ray_hit: Option<(WindowId, Vec2)>,
    ) -> DragCursorHint {
        self.hover_cursor_inner(
            PointerContext::new(output_id, screen_px, viewport, camera, wm),
            &SurfaceDecorations {
                hud_layers,
                title_bars,
                titlebar_height,
            },
            Some(precomputed_ray_hit),
        )
    }

    fn hover_cursor_inner<D: Borrow<UiDrawList>>(
        &self,
        ctx: PointerContext<'_>,
        deco: &SurfaceDecorations<'_, D>,
        precomputed_ray_hit: Option<Option<(WindowId, Vec2)>>,
    ) -> DragCursorHint {
        if self.is_active() {
            return self.current_cursor();
        }
        if hits_hud(deco.hud_layers, ctx.screen_px) {
            return DragCursorHint::Default;
        }
        if let Some(hit) = ctx.hit_topmost_floating() {
            let th = if ctx
                .wm
                .windows
                .get(&hit.window)
                .is_some_and(|w| w.flags.fullscreen)
            {
                0.0
            } else {
                deco.titlebar_height
            };
            if let Some(edge) = edge_at_local(hit.local, hit.width, hit.height, th > 0.0) {
                let on_button = hit.local.y > 2.0
                    && hit.local.x < hit.width - 2.0
                    && is_titlebar_button(deco.title_bars, hit.window, hit.local);
                if !on_button {
                    return edge.cursor_hint();
                }
            }
            if th > 0.0
                && hit.local.y < th
                && is_titlebar_drag_handle(deco.title_bars, hit.window, hit.local)
            {
                return DragCursorHint::Grab;
            }
            return DragCursorHint::Default;
        }
        if let Some((_, _, gutter)) = ctx.hit_split_gutter() {
            return gutter_cursor(gutter.orientation);
        }
        let window_hit = match precomputed_ray_hit {
            Some(hit) => hit,
            None => {
                let ray = ctx.screen_ray();
                let hit = ctx.wm.hit_test_ray(ctx.output, ray);
                match hit.target {
                    HitTarget::Window(win_id) => Some((win_id, hit.local_pos)),
                    _ => None,
                }
            }
        };
        if let Some((win_id, local_pos)) = window_hit {
            if let Some(win) = ctx.wm.windows.get(&win_id) {
                if !win.flags.fullscreen
                    && deco.titlebar_height > 0.0
                    && local_pos.y < deco.titlebar_height
                    && is_titlebar_drag_handle(deco.title_bars, win_id, local_pos)
                {
                    return DragCursorHint::Grab;
                }
            }
        }
        DragCursorHint::Default
    }

    /// Handle a mouse button press at `screen_px`.
    #[expect(
        clippy::too_many_arguments,
        reason = "pure drag controller takes immutable output/camera/wm/hud inputs for deterministic testing"
    )]
    pub fn on_mouse_press<D: Borrow<UiDrawList>>(
        &mut self,
        output_id: OutputId,
        screen_px: Vec2,
        viewport: (f32, f32),
        camera: &StageCamera,
        wm: &WmState,
        hud_layers: &[HudHitRegion],
        title_bars: &HashMap<WindowId, D>,
        titlebar_height: f32,
        button: MouseButton,
        mods: Modifiers,
        wm_mod: StageModKey,
    ) -> DragEvent {
        self.on_mouse_press_at(
            output_id,
            screen_px,
            viewport,
            camera,
            wm,
            hud_layers,
            title_bars,
            titlebar_height,
            button,
            mods,
            wm_mod,
            Instant::now(),
        )
    }

    /// Handle a mouse button press at `screen_px` with an explicit timestamp `now` (enabling
    /// deterministic unit tests of double-click split equalization).
    #[expect(
        clippy::too_many_arguments,
        reason = "pure drag controller takes immutable output/camera/wm/hud inputs for deterministic testing"
    )]
    pub fn on_mouse_press_at<D: Borrow<UiDrawList>>(
        &mut self,
        output_id: OutputId,
        screen_px: Vec2,
        viewport: (f32, f32),
        camera: &StageCamera,
        wm: &WmState,
        hud_layers: &[HudHitRegion],
        title_bars: &HashMap<WindowId, D>,
        titlebar_height: f32,
        button: MouseButton,
        mods: Modifiers,
        wm_mod: StageModKey,
        now: Instant,
    ) -> DragEvent {
        if let Some(drag_btn) = self.active_button() {
            return DragEvent {
                actions: Vec::new(),
                consumed: button == drag_btn,
                cursor: self.current_cursor(),
            };
        }
        if hits_hud(hud_layers, screen_px) {
            self.last_gutter_click = None;
            return DragEvent::default();
        }

        let ctx = PointerContext::new(output_id, screen_px, viewport, camera, wm);
        let deco = SurfaceDecorations {
            hud_layers,
            title_bars,
            titlebar_height,
        };

        // 1. Mod+Left (move) or Mod+Right (resize) anywhere on a floating window.
        if wm_chord_held(mods, wm_mod) {
            self.last_gutter_click = None;
            return self.press_mod_chord_floating(ctx, button);
        }

        if button != MouseButton::Left {
            self.last_gutter_click = None;
            return DragEvent::default();
        }

        // 2. Left-press on a floating window edge/corner -> ResizeFloating.
        let hit_floating = ctx.hit_topmost_floating();
        if let Some(hit) = hit_floating {
            self.last_gutter_click = None;
            if let Some(ev) = self.try_press_floating_edge(ctx, &deco, hit, button) {
                return ev;
            }
        }

        // 2.5. Left-press on a tiled split divider gutter (occluded by any floating window):
        //      double-click -> EqualizeSplits; single drag -> coupled column/stack seam resize.
        if hit_floating.is_none() {
            if let Some(ev) = self.try_press_split_gutter(ctx, button, now) {
                return ev;
            }
        }
        self.last_gutter_click = None;

        // 3. Left-press on a window's titlebar (excluding tab/close buttons):
        //    floating -> MoveFloating; tiled -> PendingTileDrag.
        self.press_titlebar(ctx, &deco, button)
    }

    fn press_mod_chord_floating(
        &mut self,
        ctx: PointerContext<'_>,
        button: MouseButton,
    ) -> DragEvent {
        let Some(hit) = ctx.hit_topmost_floating() else {
            return DragEvent::default();
        };
        let (Some(win), Some(start_rect)) = (
            ctx.wm.windows.get(&hit.window),
            ctx.wm.floating_rect(hit.window),
        ) else {
            return DragEvent::default();
        };
        let plane_z = win.pose.translation.z;
        if ray_on_z_plane(ctx.screen_ray(), plane_z).is_none() {
            return DragEvent::default();
        }
        match button {
            MouseButton::Left => {
                let grab_offset =
                    ctx.floating_grab_offset(win.pose.translation, plane_z, hit.local);
                self.state = DragState::MoveFloating {
                    window: hit.window,
                    output: ctx.output,
                    button,
                    plane_z,
                    start_screen_px: ctx.screen_px,
                    start_rect,
                    grab_offset,
                };
                DragEvent {
                    actions: vec![WmAction::RaiseFloating(hit.window)],
                    consumed: true,
                    cursor: DragCursorHint::Grabbing,
                }
            }
            MouseButton::Right => {
                let edge = edge_for_mod_right_press(hit.local, hit.width, hit.height);
                self.state = DragState::ResizeFloating {
                    window: hit.window,
                    output: ctx.output,
                    button,
                    edge,
                    plane_z,
                    start_screen_px: ctx.screen_px,
                    start_rect,
                };
                DragEvent {
                    actions: vec![
                        WmAction::RaiseFloating(hit.window),
                        WmAction::BeginResizeFloating(hit.window),
                    ],
                    consumed: true,
                    cursor: edge.cursor_hint(),
                }
            }
            _ => DragEvent::default(),
        }
    }

    fn try_press_floating_edge<D: Borrow<UiDrawList>>(
        &mut self,
        ctx: PointerContext<'_>,
        deco: &SurfaceDecorations<'_, D>,
        hit: FloatingHit,
        button: MouseButton,
    ) -> Option<DragEvent> {
        let has_titlebar = deco.titlebar_height > 0.0
            && !ctx
                .wm
                .windows
                .get(&hit.window)
                .is_some_and(|w| w.flags.fullscreen);
        let edge = edge_at_local(hit.local, hit.width, hit.height, has_titlebar)?;
        let on_button = hit.local.y > 2.0
            && hit.local.x < hit.width - 2.0
            && is_titlebar_button(deco.title_bars, hit.window, hit.local);
        if on_button {
            return None;
        }
        let (Some(win), Some(start_rect)) = (
            ctx.wm.windows.get(&hit.window),
            ctx.wm.floating_rect(hit.window),
        ) else {
            return None;
        };
        let plane_z = win.pose.translation.z;
        if ray_on_z_plane(ctx.screen_ray(), plane_z).is_none() {
            return Some(DragEvent::default());
        }
        self.state = DragState::ResizeFloating {
            window: hit.window,
            output: ctx.output,
            button,
            edge,
            plane_z,
            start_screen_px: ctx.screen_px,
            start_rect,
        };
        Some(DragEvent {
            actions: vec![
                WmAction::RaiseFloating(hit.window),
                WmAction::BeginResizeFloating(hit.window),
            ],
            consumed: true,
            cursor: edge.cursor_hint(),
        })
    }

    fn try_press_split_gutter(
        &mut self,
        ctx: PointerContext<'_>,
        button: MouseButton,
        now: Instant,
    ) -> Option<DragEvent> {
        let (workspace, local_px, gutter) = ctx.hit_split_gutter()?;
        let cursor = gutter_cursor(gutter.orientation);
        let is_double_click = self.last_gutter_click.is_some_and(|prev| {
            prev.matches_double_click(ctx.output, workspace, gutter, ctx.screen_px, now)
        });
        if is_double_click {
            self.last_gutter_click = None;
            return Some(DragEvent {
                actions: vec![WmAction::EqualizeSplits],
                consumed: true,
                cursor,
            });
        }
        self.last_gutter_click = Some(GutterClick {
            output: ctx.output,
            workspace,
            orientation: gutter.orientation,
            col: gutter.col,
            row: gutter.row,
            at: now,
            screen_px: ctx.screen_px,
        });
        let begin_action = match gutter.orientation {
            GutterOrientation::Vertical => {
                let mid_x = gutter.rect.x + gutter.rect.width * 0.5;
                self.state = DragState::ResizeColumnSeam {
                    output: ctx.output,
                    workspace,
                    left_col: gutter.col,
                    button,
                    grab_offset_x: local_px.x - mid_x,
                    start_screen_px: ctx.screen_px,
                };
                WmAction::BeginResizeColumnSeam {
                    left_col: gutter.col,
                }
            }
            GutterOrientation::Horizontal => {
                if let Some(top_idx) = gutter.row {
                    let mid_y = gutter.rect.y + gutter.rect.height * 0.5;
                    self.state = DragState::ResizeStackSeam {
                        output: ctx.output,
                        workspace,
                        col: gutter.col,
                        top_idx,
                        button,
                        grab_offset_y: local_px.y - mid_y,
                        start_screen_px: ctx.screen_px,
                    };
                    WmAction::BeginResizeStackSeam {
                        col: gutter.col,
                        top_idx,
                    }
                } else {
                    return Some(DragEvent::default());
                }
            }
        };
        Some(DragEvent {
            actions: vec![begin_action],
            consumed: true,
            cursor,
        })
    }

    fn press_titlebar<D: Borrow<UiDrawList>>(
        &mut self,
        ctx: PointerContext<'_>,
        deco: &SurfaceDecorations<'_, D>,
        button: MouseButton,
    ) -> DragEvent {
        let ray = ctx.screen_ray();
        let hit = ctx.wm.hit_test_ray(ctx.output, ray);
        let HitTarget::Window(win_id) = hit.target else {
            return DragEvent::default();
        };
        let Some(win) = ctx.wm.windows.get(&win_id) else {
            return DragEvent::default();
        };
        if win.flags.fullscreen
            || deco.titlebar_height <= 0.0
            || hit.local_pos.y >= deco.titlebar_height
        {
            return DragEvent::default();
        }
        if !is_titlebar_drag_handle(deco.title_bars, win_id, hit.local_pos) {
            return DragEvent::default();
        }

        if ctx.wm.is_floating_window(win_id) {
            let Some(start_rect) = ctx.wm.floating_rect(win_id) else {
                return DragEvent::default();
            };
            let plane_z = win.pose.translation.z;
            if ray_on_z_plane(ray, plane_z).is_none() {
                return DragEvent::default();
            }
            let grab_offset =
                ctx.floating_grab_offset(win.pose.translation, plane_z, hit.local_pos);
            self.state = DragState::MoveFloating {
                window: win_id,
                output: ctx.output,
                button,
                plane_z,
                start_screen_px: ctx.screen_px,
                start_rect,
                grab_offset,
            };
            DragEvent {
                actions: vec![WmAction::RaiseFloating(win_id)],
                consumed: true,
                cursor: DragCursorHint::Grabbing,
            }
        } else {
            let Some(&workspace) = ctx.wm.window_workspace.get(&win_id) else {
                return DragEvent::default();
            };
            self.state = DragState::PendingTileDrag {
                window: win_id,
                workspace,
                output: ctx.output,
                button,
                start_screen_px: ctx.screen_px,
            };
            DragEvent {
                actions: vec![WmAction::FocusWindow(win_id)],
                consumed: true,
                cursor: DragCursorHint::Grab,
            }
        }
    }

    /// Initiate an interactive move from a client-side decoration request (`xdg_toplevel.move`).
    pub fn begin_client_move(
        &mut self,
        output_id: OutputId,
        win_id: WindowId,
        screen_px: Vec2,
        viewport: (f32, f32),
        camera: &StageCamera,
        wm: &WmState,
    ) -> DragEvent {
        let Some(win) = wm.windows.get(&win_id) else {
            return DragEvent::default();
        };
        if win.flags.fullscreen {
            return DragEvent::default();
        }
        if win.flags.floating {
            let Some(start_rect) = win.floating_rect else {
                return DragEvent::default();
            };
            let ctx = PointerContext::new(output_id, screen_px, viewport, camera, wm);
            let plane_z = win.pose.translation.z;
            let grab_offset = ctx.floating_grab_offset(
                win.pose.translation,
                plane_z,
                Vec2::new(start_rect.width * 0.5, 12.0),
            );
            self.state = DragState::MoveFloating {
                window: win_id,
                output: output_id,
                button: MouseButton::Left,
                plane_z,
                start_screen_px: screen_px,
                start_rect,
                grab_offset,
            };
            DragEvent {
                actions: vec![WmAction::RaiseFloating(win_id)],
                consumed: true,
                cursor: DragCursorHint::Grabbing,
            }
        } else {
            let Some(&workspace) = wm.window_workspace.get(&win_id) else {
                return DragEvent::default();
            };
            let ctx = PointerContext::new(output_id, screen_px, viewport, camera, wm);
            let (target_ws, strip_pt) = ctx
                .screen_to_workspace_strip()
                .unwrap_or((workspace, Vec2::ZERO));
            self.state = DragState::TileReorder {
                window: win_id,
                workspace: target_ws,
                output: output_id,
                button: MouseButton::Left,
                strip_pt,
            };
            DragEvent {
                actions: vec![WmAction::FocusWindow(win_id)],
                consumed: true,
                cursor: DragCursorHint::Grabbing,
            }
        }
    }

    /// Initiate an interactive resize from a client-side decoration request (`xdg_toplevel.resize`).
    pub fn begin_client_resize(
        &mut self,
        output_id: OutputId,
        win_id: WindowId,
        xdg_edges: u32,
        screen_px: Vec2,
        wm: &WmState,
    ) -> DragEvent {
        let Some(edge) = ResizeEdge::from_xdg_edges(xdg_edges) else {
            return DragEvent::default();
        };
        let Some(win) = wm.windows.get(&win_id) else {
            return DragEvent::default();
        };
        if !win.flags.floating || win.flags.fullscreen {
            return DragEvent::default();
        }
        let Some(start_rect) = win.floating_rect else {
            return DragEvent::default();
        };
        self.state = DragState::ResizeFloating {
            window: win_id,
            output: output_id,
            button: MouseButton::Left,
            edge,
            plane_z: win.pose.translation.z,
            start_screen_px: screen_px,
            start_rect,
        };
        DragEvent {
            actions: vec![
                WmAction::RaiseFloating(win_id),
                WmAction::BeginResizeFloating(win_id),
            ],
            consumed: true,
            cursor: edge.cursor_hint(),
        }
    }
}
