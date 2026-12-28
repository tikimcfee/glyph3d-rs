//! Pointer motion updates and mouse button release completion for [`DragController`].

use glam::Vec2;
use glyph_compose::StageCamera;
use glyph_port::MouseButton;
use glyph_wm::{CameraProjection, GutterOrientation, OutputId, WmAction, WmState};

use super::geometry::{compute_resized_rect, PointerContext};
use super::types::{DragCursorHint, DragEvent, DragState, DRAG_DEADZONE_PX};
use super::DragController;

impl DragController {
    /// Handle pointer motion at `screen_px`.
    pub fn on_mouse_move(
        &mut self,
        output_id: OutputId,
        screen_px: Vec2,
        viewport: (f32, f32),
        camera: &StageCamera,
        wm: &WmState,
    ) -> DragEvent {
        let ctx = PointerContext::new(output_id, screen_px, viewport, camera, wm);
        match self.state {
            DragState::Idle => DragEvent::default(),
            DragState::PendingTileDrag {
                window,
                workspace,
                output,
                button,
                start_screen_px,
            } => {
                if !wm.windows.contains_key(&window) {
                    self.state = DragState::Idle;
                    return DragEvent::default();
                }
                if output != output_id {
                    return DragEvent {
                        actions: Vec::new(),
                        consumed: true,
                        cursor: DragCursorHint::Grab,
                    };
                }
                if (screen_px - start_screen_px).length() >= DRAG_DEADZONE_PX {
                    let (target_ws, strip_pt) = ctx
                        .screen_to_workspace_strip()
                        .unwrap_or((workspace, Vec2::ZERO));
                    self.state = DragState::TileReorder {
                        window,
                        workspace: target_ws,
                        output,
                        button,
                        strip_pt,
                    };
                    return DragEvent {
                        actions: Vec::new(),
                        consumed: true,
                        cursor: DragCursorHint::Grabbing,
                    };
                }
                DragEvent {
                    actions: Vec::new(),
                    consumed: true,
                    cursor: DragCursorHint::Grab,
                }
            }
            DragState::TileReorder {
                window,
                ref mut workspace,
                output,
                ref mut strip_pt,
                ..
            } => {
                if !wm.windows.contains_key(&window) {
                    self.state = DragState::Idle;
                    return DragEvent::default();
                }
                if output == output_id {
                    if let Some((ws, pt)) = ctx.screen_to_workspace_strip() {
                        *workspace = ws;
                        *strip_pt = pt;
                    }
                }
                DragEvent {
                    actions: Vec::new(),
                    consumed: true,
                    cursor: DragCursorHint::Grabbing,
                }
            }
            DragState::MoveFloating {
                window,
                output,
                plane_z,
                start_screen_px,
                start_rect,
                grab_offset,
                ..
            } => {
                if !wm.is_floating_window(window) {
                    self.state = DragState::Idle;
                    return DragEvent::default();
                }
                if output != output_id {
                    return DragEvent {
                        actions: Vec::new(),
                        consumed: true,
                        cursor: DragCursorHint::Grabbing,
                    };
                }
                let zoomed_out = wm.outputs.get(&output).is_some_and(|o| o.overview)
                    || wm.projection == CameraProjection::Perspective;
                if zoomed_out {
                    let Some((workspace, pt)) =
                        ctx.floating_target_in_workspace(window, grab_offset, plane_z)
                    else {
                        return DragEvent {
                            actions: Vec::new(),
                            consumed: true,
                            cursor: DragCursorHint::Grabbing,
                        };
                    };
                    return DragEvent {
                        actions: vec![WmAction::MoveFloatingToWorkspace {
                            window,
                            workspace,
                            x: pt.x,
                            y: pt.y,
                        }],
                        consumed: true,
                        cursor: DragCursorHint::Grabbing,
                    };
                }
                // Flat 1:1 mode: use the live post-raise z-plane and project BOTH start & current
                // screen points through the current camera so camera pans or grazing rays never
                // jump/teleport.
                let z = wm
                    .windows
                    .get(&window)
                    .map_or(plane_z, |w| w.pose.translation.z);
                let Some(delta) = ctx.world_delta_from(start_screen_px, z) else {
                    return DragEvent {
                        actions: Vec::new(),
                        consumed: true,
                        cursor: DragCursorHint::Grabbing,
                    };
                };
                DragEvent {
                    actions: vec![WmAction::MoveFloating {
                        window,
                        x: start_rect.x + delta.x,
                        y: start_rect.y + delta.y,
                    }],
                    consumed: true,
                    cursor: DragCursorHint::Grabbing,
                }
            }
            DragState::ResizeFloating {
                window,
                output,
                edge,
                plane_z,
                start_screen_px,
                start_rect,
                ..
            } => {
                if !wm.is_floating_window(window) {
                    self.state = DragState::Idle;
                    return DragEvent {
                        actions: vec![WmAction::EndResizeDrag],
                        consumed: false,
                        cursor: DragCursorHint::Default,
                    };
                }
                if output != output_id {
                    return DragEvent {
                        actions: Vec::new(),
                        consumed: true,
                        cursor: edge.cursor_hint(),
                    };
                }
                let z = wm
                    .windows
                    .get(&window)
                    .map_or(plane_z, |w| w.pose.translation.z);
                let Some(delta) = ctx.world_delta_from(start_screen_px, z) else {
                    return DragEvent {
                        actions: Vec::new(),
                        consumed: true,
                        cursor: edge.cursor_hint(),
                    };
                };
                let next = compute_resized_rect(start_rect, edge, delta, wm, window, output);
                DragEvent {
                    actions: vec![WmAction::ResizeFloating {
                        window,
                        x: next.x,
                        y: next.y,
                        width: next.width,
                        height: next.height,
                    }],
                    consumed: true,
                    cursor: edge.cursor_hint(),
                }
            }
            DragState::ResizeColumnSeam {
                output,
                workspace,
                left_col,
                grab_offset_x,
                start_screen_px,
                ..
            } => {
                if (screen_px - start_screen_px).length() >= DRAG_DEADZONE_PX {
                    self.last_gutter_click = None;
                }
                if output != output_id {
                    return DragEvent {
                        actions: Vec::new(),
                        consumed: true,
                        cursor: DragCursorHint::ColResize,
                    };
                }
                let active_ok = wm
                    .outputs
                    .get(&output)
                    .is_some_and(|o| o.active_workspace == workspace && !o.overview);
                let Some(gutter) = active_ok
                    .then(|| {
                        wm.split_gutters(output).into_iter().find(|g| {
                            g.orientation == GutterOrientation::Vertical && g.col == left_col
                        })
                    })
                    .flatten()
                else {
                    self.state = DragState::Idle;
                    return DragEvent {
                        actions: vec![WmAction::EndResizeDrag],
                        consumed: false,
                        cursor: DragCursorHint::Default,
                    };
                };
                let Some((_, local_px)) = ctx.screen_to_output_local() else {
                    return DragEvent {
                        actions: Vec::new(),
                        consumed: true,
                        cursor: DragCursorHint::ColResize,
                    };
                };
                let cur_mid_x = gutter.rect.x + gutter.rect.width * 0.5;
                let delta_px = (local_px.x - grab_offset_x) - cur_mid_x;
                let actions = if delta_px.is_finite() && delta_px.abs() >= 0.25 {
                    vec![WmAction::ResizeColumnSeam { left_col, delta_px }]
                } else {
                    Vec::new()
                };
                DragEvent {
                    actions,
                    consumed: true,
                    cursor: DragCursorHint::ColResize,
                }
            }
            DragState::ResizeStackSeam {
                output,
                workspace,
                col,
                top_idx,
                grab_offset_y,
                start_screen_px,
                ..
            } => {
                if (screen_px - start_screen_px).length() >= DRAG_DEADZONE_PX {
                    self.last_gutter_click = None;
                }
                if output != output_id {
                    return DragEvent {
                        actions: Vec::new(),
                        consumed: true,
                        cursor: DragCursorHint::RowResize,
                    };
                }
                let active_ok = wm
                    .outputs
                    .get(&output)
                    .is_some_and(|o| o.active_workspace == workspace && !o.overview);
                let Some(gutter) = active_ok
                    .then(|| {
                        wm.split_gutters(output).into_iter().find(|g| {
                            g.orientation == GutterOrientation::Horizontal
                                && g.col == col
                                && g.row == Some(top_idx)
                        })
                    })
                    .flatten()
                else {
                    self.state = DragState::Idle;
                    return DragEvent {
                        actions: vec![WmAction::EndResizeDrag],
                        consumed: false,
                        cursor: DragCursorHint::Default,
                    };
                };
                let Some((_, local_px)) = ctx.screen_to_output_local() else {
                    return DragEvent {
                        actions: Vec::new(),
                        consumed: true,
                        cursor: DragCursorHint::RowResize,
                    };
                };
                let cur_mid_y = gutter.rect.y + gutter.rect.height * 0.5;
                let delta_px = (local_px.y - grab_offset_y) - cur_mid_y;
                let actions = if delta_px.is_finite() && delta_px.abs() >= 0.25 {
                    vec![WmAction::ResizeStackSeam {
                        col,
                        top_idx,
                        delta_px,
                    }]
                } else {
                    Vec::new()
                };
                DragEvent {
                    actions,
                    consumed: true,
                    cursor: DragCursorHint::RowResize,
                }
            }
        }
    }

    /// Handle a mouse button release at `screen_px`.
    pub fn on_mouse_release(
        &mut self,
        output_id: OutputId,
        screen_px: Vec2,
        viewport: (f32, f32),
        camera: &StageCamera,
        wm: &WmState,
        button: MouseButton,
    ) -> DragEvent {
        match self.state {
            DragState::Idle => DragEvent::default(),
            DragState::PendingTileDrag {
                button: drag_btn, ..
            } => {
                if button != drag_btn {
                    return DragEvent {
                        actions: Vec::new(),
                        consumed: false,
                        cursor: self.current_cursor(),
                    };
                }
                self.state = DragState::Idle;
                DragEvent {
                    actions: Vec::new(),
                    consumed: true,
                    cursor: DragCursorHint::Default,
                }
            }
            DragState::TileReorder {
                window,
                workspace,
                output,
                button: drag_btn,
                strip_pt,
            } => {
                if button != drag_btn {
                    return DragEvent {
                        actions: Vec::new(),
                        consumed: false,
                        cursor: DragCursorHint::Grabbing,
                    };
                }
                let (drop_ws, drop_pt) = if output == output_id {
                    PointerContext::new(output_id, screen_px, viewport, camera, wm)
                        .screen_to_workspace_strip()
                        .unwrap_or((workspace, strip_pt))
                } else {
                    (workspace, strip_pt)
                };
                self.state = DragState::Idle;
                let actions = if wm.windows.contains_key(&window) {
                    vec![WmAction::DropWindow {
                        window,
                        workspace: drop_ws,
                        local_x: drop_pt.x,
                        local_y: drop_pt.y,
                    }]
                } else {
                    Vec::new()
                };
                DragEvent {
                    actions,
                    consumed: true,
                    cursor: DragCursorHint::Default,
                }
            }
            DragState::MoveFloating {
                window,
                output,
                button: drag_btn,
                ..
            } => {
                if button != drag_btn {
                    return DragEvent {
                        actions: Vec::new(),
                        consumed: false,
                        cursor: self.current_cursor(),
                    };
                }
                self.state = DragState::Idle;
                let moved_off_active = wm.is_floating_window(window)
                    && wm.window_workspace.get(&window).is_some_and(|&ws| {
                        wm.outputs
                            .get(&output)
                            .is_some_and(|o| o.active_workspace != ws)
                    });
                let actions = if moved_off_active {
                    vec![WmAction::RaiseFloating(window)]
                } else {
                    Vec::new()
                };
                DragEvent {
                    actions,
                    consumed: true,
                    cursor: DragCursorHint::Default,
                }
            }
            DragState::ResizeFloating {
                button: drag_btn, ..
            }
            | DragState::ResizeColumnSeam {
                button: drag_btn, ..
            }
            | DragState::ResizeStackSeam {
                button: drag_btn, ..
            } => {
                if button != drag_btn {
                    return DragEvent {
                        actions: Vec::new(),
                        consumed: false,
                        cursor: self.current_cursor(),
                    };
                }
                self.state = DragState::Idle;
                DragEvent {
                    actions: vec![WmAction::EndResizeDrag],
                    consumed: true,
                    cursor: DragCursorHint::Default,
                }
            }
        }
    }
}
