//! Top-level [`WmState`] coordinating outputs, workspaces, windows, layer surfaces, seat focus,
//! layout passes, and the typed [`WmEffect`] outbox.

use std::collections::BTreeMap;

use glam::Vec3;

use crate::actions::{CameraProjection, WmAction, WmEffect};
use crate::geom::{Bounds3D, ClipBox, Ray3D, Rect2D, Transform3D};
use crate::ids::{ConfigureSerial, LayerSurfaceId, OutputId, SurfaceId, WindowId, WorkspaceId};
use crate::layer::{arrange_layers, LayerSurface, PlacedLayer};
use crate::layout::{Centering, LayoutInput, PlacedWindow};
use crate::output::Output;
use crate::seat::{HitTarget, PointerHit, Seat};
use crate::store::{OutputSnapshot, WindowSnapshot, WmSnapshot, WorkspaceSnapshot, STORE_VERSION};
use crate::strip::StripLayout;
use crate::surface::{SizeConstraints, Window, WindowConfigure};
use crate::workspace::Workspace;

/// Specification for opening a new managed window in [`WmState::open_window`].
#[derive(Clone, Debug, PartialEq)]
pub struct WindowSpec {
    pub surface: SurfaceId,
    pub title: String,
    pub app_id: String,
    pub constraints: SizeConstraints,
    pub initial_depth: f32,
    pub takes_key_focus: bool,
    pub workspace: Option<WorkspaceId>,
}

impl WindowSpec {
    #[must_use]
    pub fn new(surface: SurfaceId, title: impl Into<String>, app_id: impl Into<String>) -> Self {
        Self {
            surface,
            title: title.into(),
            app_id: app_id.into(),
            constraints: SizeConstraints::default(),
            initial_depth: 0.0,
            takes_key_focus: true,
            workspace: None,
        }
    }
}

/// Pure-data 3D window manager state machine.
pub struct WmState {
    next_id: u64,
    next_serial: ConfigureSerial,
    pub projection: CameraProjection,
    pub gap: f32,
    pub pad: f32,
    pub centering: Centering,
    pub workspace_z_spacing: f32,
    pub workspace_y_spacing: f32,
    pub outputs: BTreeMap<OutputId, Output>,
    pub workspaces: BTreeMap<WorkspaceId, Workspace>,
    pub windows: BTreeMap<WindowId, Window>,
    pub window_workspace: BTreeMap<WindowId, WorkspaceId>,
    pub surface_window: BTreeMap<SurfaceId, WindowId>,
    pub layers: BTreeMap<LayerSurfaceId, LayerSurface>,
    pub seat: Seat,
    effects: Vec<WmEffect>,
}

impl Default for WmState {
    fn default() -> Self {
        Self::new()
    }
}

impl WmState {
    #[must_use]
    pub fn new() -> Self {
        Self {
            next_id: 1,
            next_serial: ConfigureSerial(1),
            projection: CameraProjection::Ortho,
            gap: 8.0,
            pad: 8.0,
            centering: Centering::OnOverflow,
            workspace_z_spacing: 0.0,
            workspace_y_spacing: 120.0,
            outputs: BTreeMap::new(),
            workspaces: BTreeMap::new(),
            windows: BTreeMap::new(),
            window_workspace: BTreeMap::new(),
            surface_window: BTreeMap::new(),
            layers: BTreeMap::new(),
            seat: Seat::default(),
            effects: Vec::new(),
        }
    }

    fn alloc_id(&mut self) -> u64 {
        let id = self.next_id;
        self.next_id += 1;
        id
    }

    fn alloc_serial(&mut self) -> ConfigureSerial {
        let s = self.next_serial;
        self.next_serial = self.next_serial.next();
        s
    }

    /// Add a display output with one initial scrolling-strip workspace.
    pub fn add_output(
        &mut self,
        name: impl Into<String>,
        logical_size: (f32, f32),
        scale_factor: f32,
    ) -> (OutputId, WorkspaceId) {
        let out_id = OutputId(self.alloc_id());
        let ws_id = WorkspaceId(self.alloc_id());
        let ws = Workspace::new(ws_id, "1", out_id, Vec3::ZERO, Box::new(StripLayout::new()));
        let output = Output::new(out_id, name, logical_size, scale_factor, ws_id);
        self.workspaces.insert(ws_id, ws);
        self.outputs.insert(out_id, output);
        if self.seat.active_output.is_none() {
            self.seat.active_output = Some(out_id);
        }
        self.effects.push(WmEffect::Damage { output: out_id });
        (out_id, ws_id)
    }

    /// Register a new window bound to `spec.surface` on `spec.workspace` (or the active workspace).
    pub fn open_window(&mut self, spec: WindowSpec) -> Option<WindowId> {
        let ws_id = spec.workspace.or_else(|| {
            self.seat
                .active_output
                .and_then(|o| self.outputs.get(&o))
                .map(|o| o.active_workspace)
        })?;
        if !self.workspaces.contains_key(&ws_id) {
            return None;
        }
        let win_id = WindowId(self.alloc_id());
        let win = Window::new(
            win_id,
            spec.surface,
            spec.title,
            spec.app_id,
            spec.constraints,
            spec.initial_depth,
            spec.takes_key_focus,
        );
        let near = self
            .workspaces
            .get(&ws_id)
            .and_then(|ws| ws.layout.active_window());
        self.windows.insert(win_id, win);
        self.window_workspace.insert(win_id, ws_id);
        self.surface_window.insert(spec.surface, win_id);
        if let Some(ws) = self.workspaces.get_mut(&ws_id) {
            ws.layout.insert_window(win_id, near, spec.takes_key_focus);
        }
        if spec.takes_key_focus {
            let prev = self.seat.keyboard_focus;
            self.seat.set_keyboard_focus(Some(win_id));
            self.effects.push(WmEffect::FocusChanged {
                previous: prev,
                current: Some(win_id),
            });
        }
        self.relayout_all();
        Some(win_id)
    }

    /// Record a surface's commit acknowledgement and actual committed size.
    pub fn commit_surface(
        &mut self,
        surface: SurfaceId,
        ack_configure: Option<ConfigureSerial>,
        committed_size: (f32, f32),
    ) -> bool {
        let Some(&win_id) = self.surface_window.get(&surface) else {
            return false;
        };
        let Some(win) = self.windows.get_mut(&win_id) else {
            return false;
        };
        if let Some(serial) = ack_configure {
            if serial >= win.acked_serial {
                win.acked_serial = serial;
            }
            if win.pending_configure.is_some_and(|c| c.serial <= serial) {
                win.pending_configure = None;
            }
        }
        win.committed_size = committed_size;
        if let Some(ws_id) = self.window_workspace.get(&win_id).copied() {
            if let Some(ws) = self.workspaces.get(&ws_id) {
                self.effects.push(WmEffect::Damage { output: ws.output });
            }
        }
        true
    }

    /// Execute a [`WmAction`] and emit resulting [`WmEffect`]s.
    pub fn dispatch(&mut self, action: WmAction) {
        match action {
            WmAction::ToggleProjection => {
                self.projection = match self.projection {
                    CameraProjection::Ortho => CameraProjection::Perspective,
                    CameraProjection::Perspective => CameraProjection::Ortho,
                };
                if let Some(output) = self.seat.active_output {
                    self.effects.push(WmEffect::ProjectionChanged {
                        output,
                        projection: self.projection,
                    });
                    self.effects.push(WmEffect::Damage { output });
                }
            }
            WmAction::SetProjection(p) => {
                self.projection = p;
                if let Some(output) = self.seat.active_output {
                    self.effects.push(WmEffect::ProjectionChanged {
                        output,
                        projection: p,
                    });
                    self.effects.push(WmEffect::Damage { output });
                }
            }
            WmAction::ResizeOutput {
                output,
                logical_size,
                scale_factor,
            } => {
                if let Some(out) = self.outputs.get_mut(&output) {
                    out.logical_size = logical_size;
                    out.scale_factor = scale_factor.max(0.25);
                    self.relayout_all();
                }
            }
            _ => {
                // Stage 0 stub: Lane A implements all remaining WmActions + workspace switching + overview + drag-drop.
            }
        }
    }

    /// Compute working area and placed layer surfaces for `output`.
    #[must_use]
    pub fn layers_for_output(&self, output: OutputId) -> (Rect2D, Vec<PlacedLayer>) {
        let Some(out) = self.outputs.get(&output) else {
            return (Rect2D::ZERO, Vec::new());
        };
        let matching: Vec<&LayerSurface> = self
            .layers
            .values()
            .filter(|ls| ls.output == output)
            .collect();
        arrange_layers(out.logical_size, &matching)
    }

    /// Recompute layout poses, clip boxes, and pending `Configure` effects for all workspaces.
    pub fn relayout_all(&mut self) {
        let out_ids: Vec<OutputId> = self.outputs.keys().copied().collect();
        for out_id in out_ids {
            let (working_area, _) = self.layers_for_output(out_id);
            let input = LayoutInput {
                working_area,
                gap: self.gap,
                pad: self.pad,
                centering: self.centering,
            };
            let ws_ids: Vec<WorkspaceId> = self
                .outputs
                .get(&out_id)
                .map(|o| o.workspaces.clone())
                .unwrap_or_default();
            for (row_idx, ws_id) in ws_ids.into_iter().enumerate() {
                let row_y = -(row_idx as f32) * (working_area.height + self.workspace_y_spacing);
                let row_z = -(row_idx as f32) * self.workspace_z_spacing;
                if let Some(ws) = self.workspaces.get_mut(&ws_id) {
                    ws.world_origin = Vec3::new(working_area.x, -working_area.y + row_y, row_z);
                }
                let placed: Vec<PlacedWindow> = match self.workspaces.get(&ws_id) {
                    Some(ws) => {
                        let depths: BTreeMap<WindowId, f32> = self
                            .windows
                            .iter()
                            .map(|(&id, w)| (id, w.bounds.depth))
                            .collect();
                        ws.layout.layout(input, ws.world_origin, &|id| {
                            depths.get(&id).copied().unwrap_or(0.0)
                        })
                    }
                    None => Vec::new(),
                };
                for p in placed {
                    let serial = self.alloc_serial();
                    if let Some(win) = self.windows.get_mut(&p.id) {
                        let (cw, ch) = win.constraints.clamp_size(p.bounds.width, p.bounds.height);
                        win.pose = p.pose;
                        win.bounds = Bounds3D::volume(cw, ch, p.bounds.depth);
                        win.clip = Some(ClipBox::from_slab(win.pose, win.bounds));
                        win.flags.focused = self.seat.keyboard_focus == Some(p.id);
                        let cfg = WindowConfigure {
                            serial,
                            width: cw,
                            height: ch,
                            depth: p.bounds.depth,
                            flags: win.flags,
                        };
                        win.pending_configure = Some(cfg);
                        self.effects.push(WmEffect::ConfigureWindow {
                            window: p.id,
                            surface: win.surface,
                            configure: cfg,
                        });
                    }
                }
            }
            self.effects.push(WmEffect::Damage { output: out_id });
        }
    }

    /// Ray-hit test against all visible windows on `output`'s active workspace (or all workspaces in overview/perspective).
    #[must_use]
    pub fn hit_test_ray(&self, output: OutputId, ray: Ray3D) -> PointerHit {
        let mut best: Option<PointerHit> = None;
        let Some(out) = self.outputs.get(&output) else {
            return PointerHit {
                target: HitTarget::Empty,
                local_pos: glam::Vec2::ZERO,
                distance: f32::INFINITY,
            };
        };
        let ws_iter: Vec<WorkspaceId> =
            if out.overview || self.projection == CameraProjection::Perspective {
                out.workspaces.clone()
            } else {
                vec![out.active_workspace]
            };
        for ws_id in ws_iter {
            let Some(ws) = self.workspaces.get(&ws_id) else {
                continue;
            };
            for win_id in ws
                .layout
                .windows()
                .into_iter()
                .chain(ws.floating.iter().copied())
            {
                let Some(win) = self.windows.get(&win_id) else {
                    continue;
                };
                if let Some((dist, local_pos)) = ray.intersect_slab_front(win.pose, win.bounds) {
                    if best.is_none_or(|b| dist < b.distance) {
                        best = Some(PointerHit {
                            target: HitTarget::Window(win_id),
                            local_pos,
                            distance: dist,
                        });
                    }
                }
            }
        }
        best.unwrap_or(PointerHit {
            target: HitTarget::Empty,
            local_pos: glam::Vec2::ZERO,
            distance: f32::INFINITY,
        })
    }

    /// Drain all pending host effects since the last drain.
    pub fn drain_effects(&mut self) -> Vec<WmEffect> {
        std::mem::take(&mut self.effects)
    }

    /// Build a serializable v1 snapshot of the current WM state.
    #[must_use]
    pub fn snapshot(&self) -> WmSnapshot {
        let outputs = self
            .outputs
            .values()
            .map(|o| {
                let (working_area, _) = self.layers_for_output(o.id);
                OutputSnapshot {
                    id: o.id,
                    name: o.name.clone(),
                    logical_size: o.logical_size,
                    scale_factor: o.scale_factor,
                    active_workspace: o.active_workspace,
                    workspaces: o.workspaces.clone(),
                    overview: o.overview,
                    working_area,
                }
            })
            .collect();
        let workspaces = self
            .workspaces
            .values()
            .map(|ws| WorkspaceSnapshot {
                id: ws.id,
                name: ws.name.clone(),
                output: ws.output,
                layout_mode: ws.layout_mode(),
                view_offset: ws.view_offset,
                fullscreen_window: ws.fullscreen_window,
                windows: ws.layout.windows(),
                floating: ws.floating.clone(),
                tags: ws.tags.clone(),
            })
            .collect();
        let windows = self
            .windows
            .values()
            .map(|w| WindowSnapshot {
                id: w.id,
                surface: w.surface,
                workspace: self
                    .window_workspace
                    .get(&w.id)
                    .copied()
                    .unwrap_or_default(),
                title: w.title.clone(),
                app_id: w.app_id.clone(),
                local_rect: Rect2D::new(
                    w.pose.translation.x,
                    -w.pose.translation.y,
                    w.bounds.width,
                    w.bounds.height,
                ),
                depth: w.bounds.depth,
                focused: w.flags.focused,
                fullscreen: w.flags.fullscreen,
                floating: w.flags.floating,
                urgent: w.flags.urgent,
            })
            .collect();
        WmSnapshot {
            version: STORE_VERSION,
            projection: self.projection,
            focused_window: self.seat.keyboard_focus,
            outputs,
            workspaces,
            windows,
        }
    }
}

/// Helper to build a default transform + bounds for tests.
#[must_use]
pub fn flat_slab(x: f32, y_down: f32, z: f32, width: f32, height: f32) -> (Transform3D, Bounds3D) {
    (
        Transform3D::from_translation(Vec3::new(x, -y_down, z)),
        Bounds3D::flat(width, height),
    )
}
