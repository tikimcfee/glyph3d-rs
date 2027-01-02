//! Pointer input: moves, buttons and the wheel, each offered to the receivers `route.rs`
//! lists, in order, until one takes it.

use std::time::Instant;

use glam::Vec2;
use glyph_port::MouseButton;
use glyph_wm::{CameraProjection, OutputId, WindowId, WmAction};
use winit::event::MouseScrollDelta;
use winit::event_loop::ActiveEventLoop;
use winit::window::{CursorIcon, WindowId as WinitWindowId};

use super::route::{
    route_button, route_motion, route_wheel, ButtonStage, ButtonView, MotionStage, MotionView,
    WheelStage, WheelView,
};
use crate::app::context::ContextSpot;
use crate::app::{output, StageApp};
use crate::camera_framing::perspective_ortho_equivalent_distance;
use crate::context_menu::MenuTarget;
use crate::dock::DockAction;
use crate::drag::DragCursorHint;
use crate::input::{apply_alt_orbit_drag, hit_popup_region, wm_chord_held, HoverOwner};
use crate::palette::PaletteOutcome;
use crate::providers::HostProvider;
use crate::settings::SettingsOutcome;

impl StageApp {
    pub(in crate::app) fn on_cursor_moved(
        &mut self,
        event_loop: Option<&ActiveEventLoop>,
        output_id: OutputId,
        window_id: WinitWindowId,
        position: (f64, f64),
    ) {
        let Some(scale) = self.pointer_scale_factor(output_id) else {
            return;
        };
        let pt = Vec2::new(position.0 as f32 / scale, position.1 as f32 / scale);
        self.cursor_pos.insert(window_id, pt);
        self.pointer_output = Some(output_id);

        let view = MotionView {
            palette_open: self.palette_open_on(output_id),
            spawn_modal_open: self.spawn_modal_open_on(output_id),
            context_menu_open: self.context_menu.is_open()
                && self.context_menu.output() == Some(output_id),
            viewer_here: self.viewer_open_on(output_id),
            viewer_open: self.viewer_open_on(output_id),
            viewer_captured: self.viewer.has_pointer_capture(),
            guide_here: self.guide_open_on(output_id),
            guide_open: self.guide_open_on(output_id),
            guide_captured: self.guide.has_pointer_capture(),
            settings_here: self.settings_open_on(output_id),
            settings_open: self.settings_open_on(output_id),
            settings_captured: self.settings.has_pointer_capture(),
            orbiting_here: self.alt_orbit_drag.is_some_and(|(o, _)| o == output_id),
            dock_pointer_active: self
                .dock_for(output_id)
                .is_some_and(crate::dock::DockController::is_pointer_active),
            window_dragging: self.drag.is_active(),
            captured_surface: self.pointer_targets_captured_surface(
                output_id,
                pt,
                !self.captured_buttons.is_empty(),
            ),
        };
        for stage in route_motion(&view) {
            let consumed = match stage {
                MotionStage::Palette => {
                    self.palette_motion(output_id, pt);
                    true
                }
                MotionStage::SpawnModal => {
                    self.leave_hover();
                    let icon = self.spawn_modal.hover_cursor(pt);
                    self.set_output_cursor(output_id, icon);
                    true
                }
                MotionStage::ContextMenu => {
                    self.context_menu_motion(output_id, pt);
                    true
                }
                MotionStage::CapturedSurface => {
                    self.captured_motion(event_loop, output_id, pt);
                    true
                }
                MotionStage::ViewerCapture | MotionStage::ViewerHover => {
                    self.viewer_motion(output_id, pt)
                }
                MotionStage::GuideCapture | MotionStage::GuideHover => {
                    self.guide_motion(output_id, pt)
                }
                MotionStage::SettingsCapture | MotionStage::SettingsHover => {
                    self.settings_motion(output_id, pt)
                }
                MotionStage::Orbit => {
                    self.orbit_motion(output_id, pt);
                    true
                }
                MotionStage::DockDrag => {
                    self.dock_motion(output_id, pt);
                    true
                }
                MotionStage::WindowDrag => {
                    self.window_drag_motion(output_id, pt);
                    true
                }
                MotionStage::Hover => {
                    self.hover_motion(event_loop, output_id, pt);
                    true
                }
            };
            if consumed {
                return;
            }
        }
    }

    /// Offer a move to the floating File Viewer modal; `true` when it took it.
    fn viewer_motion(&mut self, output_id: OutputId, pt: Vec2) -> bool {
        let Some(viewport) = self.screens.get(output_id).map(|s| s.logical_size) else {
            return false;
        };
        let (consumed, cursor, redraw) = self.viewer.handle_mouse_move(pt, viewport);
        if !consumed {
            return false;
        }
        self.leave_hover();
        self.set_output_cursor(output_id, cursor);
        if redraw {
            self.screens.mark_redraw_all();
        }
        true
    }

    /// Offer a move to the floating Guide window; `true` when it took it.
    fn guide_motion(&mut self, output_id: OutputId, pt: Vec2) -> bool {
        let Some(viewport) = self.screens.get(output_id).map(|s| s.logical_size) else {
            return false;
        };
        let (consumed, cursor, redraw) = self.guide.handle_mouse_move(pt, viewport);
        if !consumed {
            return false;
        }
        self.leave_hover();
        self.set_output_cursor(output_id, cursor);
        if redraw {
            self.screens.mark_redraw_all();
        }
        true
    }

    /// Offer a move to the Settings window; `true` when it took it.
    fn settings_motion(&mut self, output_id: OutputId, pt: Vec2) -> bool {
        let Some(viewport) = self.screens.get(output_id).map(|s| s.logical_size) else {
            return false;
        };
        if let Some(outcome) = self
            .settings
            .handle_color_drag(pt, viewport, &self.live_config)
        {
            self.leave_hover();
            self.apply_settings_outcome(outcome);
            return true;
        }
        let (consumed, cursor, redraw) = self.settings.handle_mouse_move(pt, viewport);
        if !consumed {
            return false;
        }
        self.leave_hover();
        self.set_output_cursor(output_id, cursor);
        if redraw {
            self.screens.mark_redraw_all();
        }
        true
    }

    fn orbit_motion(&mut self, output_id: OutputId, pt: Vec2) {
        let Some((_, prev_pt)) = self.alt_orbit_drag else {
            return;
        };
        let delta = pt - prev_pt;
        self.alt_orbit_drag = Some((output_id, pt));
        let entering_perspective = self.wm.projection != CameraProjection::Perspective;
        if let Some(out) = self.outputs.get_mut(&output_id) {
            out.user_orbited_3d = true;
        }
        if let Some(scr) = self.screens.get_mut(output_id) {
            if entering_perspective && scr.camera.projection == CameraProjection::Ortho {
                let vis_h = scr.logical_size.1 / scr.camera.zoom.max(0.08);
                let d = perspective_ortho_equivalent_distance(vis_h, scr.target_camera.fov_y);
                scr.camera.projection = CameraProjection::Perspective;
                scr.camera.yaw = 0.0;
                scr.camera.pitch = 0.0;
                scr.camera.zoom = 1.0;
                scr.camera.distance = d;
                scr.target_camera.yaw = 0.0;
                scr.target_camera.pitch = 0.0;
                scr.target_camera.zoom = 1.0;
                scr.target_camera.distance = d;
            }
            apply_alt_orbit_drag(&mut scr.target_camera, delta);
        }
        self.screens.mark_redraw(output_id);
        if entering_perspective {
            self.wm
                .dispatch(WmAction::SetProjection(CameraProjection::Perspective));
            self.drain_wm_effects();
        }
    }

    fn dock_motion(&mut self, output_id: OutputId, pt: Vec2) {
        let Some(viewport) = self.screens.get(output_id).map(|s| s.logical_size) else {
            return;
        };
        let Some(ev) = self
            .dock_for_mut(output_id)
            .map(|dock| dock.on_mouse_move(output_id, pt, viewport))
        else {
            return;
        };
        if ev.config_mutated {
            self.sync_dock_layer_for_output(output_id);
        }
        if let Some(icon) = ev.cursor {
            self.set_output_cursor(output_id, icon);
        }
        if ev.redraw || ev.config_mutated {
            self.drain_wm_effects();
            self.screens.mark_redraw(output_id);
        }
    }

    fn window_drag_motion(&mut self, output_id: OutputId, pt: Vec2) {
        let Some((viewport, camera)) = self.output_view(output_id) else {
            return;
        };
        let ev = self
            .drag
            .on_mouse_move(output_id, pt, viewport, &camera, &self.wm);
        for action in ev.actions {
            self.dispatch_wm_action(action);
        }
        self.drain_wm_effects();
        self.set_output_cursor(output_id, ev.cursor.to_winit_cursor());
        self.screens.mark_redraw_all();
    }

    /// Hover over popups, windows, title bars, the dock and the canvas: pointer focus and the
    /// cursor. Borrows last frame's HUD regions instead of cloning their draw lists.
    fn hover_motion(
        &mut self,
        event_loop: Option<&ActiveEventLoop>,
        output_id: OutputId,
        pt: Vec2,
    ) {
        let Some((viewport, camera)) = self.output_view(output_id) else {
            return;
        };
        let titlebar_height = self.live_config.theme.titlebar_height;
        let popups = self.active_popup_hit_regions(output_id);
        let hud = output::hit_regions(&self.outputs, output_id);
        let over_popup = !popups.is_empty()
            && hit_popup_region(pt, viewport, &camera, &self.wm, &popups, titlebar_height)
                .is_some();
        let mods = self.modifiers.modifiers();
        let res = self.pointer_router.route_motion_with_popups(
            output_id,
            pt,
            viewport,
            &camera,
            &self.wm,
            hud,
            &popups,
            titlebar_height,
            mods,
        );
        let drag_cursor = if over_popup || matches!(res.owner, Some(HoverOwner::HudLayer(_))) {
            DragCursorHint::Default
        } else {
            self.drag.hover_cursor_with_ray_hit(
                output_id,
                pt,
                viewport,
                &camera,
                &self.wm,
                hud,
                &self.window_titlebars,
                titlebar_height,
                res.window_ray_hit,
            )
        };
        let dock_cursor = self.outputs.get(&output_id).and_then(|o| {
            let r = o.dock_region()?;
            (!over_popup && res.owner == Some(HoverOwner::HudLayer(r.layer_id)))
                .then(|| o.dock.hover_cursor(Some(r.rect), Some(&r.draw_list), pt))
                .flatten()
        });
        // The dock row under the pointer, for the row styles that draw hover.
        let dock_hover_changed = self.outputs.get_mut(&output_id).is_some_and(|o| {
            let hit = o
                .hit_regions
                .iter()
                .find(|r| r.layer_id == o.hud.dock)
                .filter(|r| !over_popup && res.owner == Some(HoverOwner::HudLayer(r.layer_id)))
                .and_then(|r| crate::dock::dock_hit_at(Some(r.rect), Some(&r.draw_list), pt));
            o.dock.set_hovered(hit)
        });
        if dock_hover_changed {
            self.screens.mark_redraw(output_id);
        }
        let minimap_hit = self.outputs.get(&output_id).and_then(|o| {
            let r = o.hit_regions.iter().find(|r| r.layer_id == o.hud.minimap)?;
            (!over_popup && res.owner == Some(HoverOwner::HudLayer(r.layer_id)))
                .then(|| r.draw_list.hit_test(pt.x - r.rect.x, pt.y - r.rect.y))
                .flatten()
                .map(str::to_owned)
        });
        let minimap_hovered =
            StageApp::parse_minimap_hovered_workspace(minimap_hit.as_deref(), &self.wm);
        let minimap_hover_changed = self.outputs.get_mut(&output_id).is_some_and(|o| {
            if o.minimap_hovered_ws != minimap_hovered {
                o.minimap_hovered_ws = minimap_hovered;
                true
            } else {
                false
            }
        });
        if minimap_hover_changed {
            self.screens.mark_redraw(output_id);
        }
        let zoomed_out_for_empty = self.wm.outputs.get(&output_id).is_some_and(|o| o.overview)
            || self.wm.projection == CameraProjection::Perspective;
        let empty_slot_hovered = if !over_popup && zoomed_out_for_empty && res.owner.is_none() {
            self.hit_test_world_empty_slot(output_id, pt)
        } else {
            None
        };
        let empty_slot_hover_changed = self.outputs.get_mut(&output_id).is_some_and(|o| {
            if o.overview_hovered_empty_ws != empty_slot_hovered {
                o.overview_hovered_empty_ws = empty_slot_hovered;
                true
            } else {
                false
            }
        });
        if empty_slot_hover_changed {
            self.screens.mark_redraw(output_id);
        }
        let over_terminal_link = !over_popup
            && matches!(res.owner, Some(HoverOwner::WindowSurface(_, _)))
            && self.update_hovered_terminal_link(output_id, pt);
        if !over_terminal_link {
            self.clear_hovered_terminal_link();
        }
        let over_empty_cue_btn = !over_popup
            && dock_cursor.is_none()
            && self.empty_viewport_cue_hit(output_id, pt).is_some();
        let over_titlebar_chip = !over_popup
            && matches!(res.owner, Some(HoverOwner::WindowTitleBar(_)))
            && res.window_ray_hit.is_some_and(|(wid, local)| {
                self.window_titlebars
                    .get(&wid)
                    .and_then(|dl| dl.hit_test(local.x, local.y))
                    .is_some_and(|id| {
                        id.starts_with("close:")
                            || id.starts_with("tab:")
                            || id.starts_with("titlebar:pin:")
                            || id.starts_with(glyph_ui::TITLEBAR_ZLAYER_HIT_PREFIX)
                            || id.starts_with(glyph_ui::TITLEBAR_ZCHAT_HIT_PREFIX)
                            || id.starts_with(glyph_ui::TITLEBAR_ZPOP_HIT_PREFIX)
                            || id.starts_with(glyph_ui::TITLEBAR_ZRESTACK_HIT_PREFIX)
                    })
            });
        let mut pane_cursor: Option<(String, Option<u64>, glyph_port::PaneCursor)> = None;
        let icon = if let Some(icon) = dock_cursor {
            icon
        } else if minimap_hovered.is_some()
            || empty_slot_hovered.is_some()
            || over_empty_cue_btn
            || over_terminal_link
            || over_titlebar_chip
        {
            CursorIcon::Pointer
        } else if drag_cursor != DragCursorHint::Default {
            drag_cursor.to_winit_cursor()
        } else if let Some(HoverOwner::WindowSurface(win_id, sid)) = res.owner {
            match self.providers.get(&sid) {
                Some(HostProvider::Terminal(term)) => {
                    if term.wants_text_cursor(mods) {
                        CursorIcon::Text
                    } else {
                        CursorIcon::Default
                    }
                }
                Some(HostProvider::AgentChat(chat)) => {
                    let hint = res.window_ray_hit.filter(|(w, _)| *w == win_id).map_or(
                        crate::providers::ChatCursorHint::Default,
                        |(_, local)| {
                            let th = self
                                .wm
                                .windows
                                .get(&win_id)
                                .filter(|w| !w.flags.fullscreen)
                                .map_or(0.0, |_| titlebar_height);
                            chat.cursor_hint_at(local.x, (local.y - th).max(0.0))
                        },
                    );
                    match hint {
                        crate::providers::ChatCursorHint::Default => CursorIcon::Default,
                        crate::providers::ChatCursorHint::Pointer => CursorIcon::Pointer,
                        crate::providers::ChatCursorHint::Text => CursorIcon::Text,
                        crate::providers::ChatCursorHint::NsResize => CursorIcon::NsResize,
                    }
                }
                Some(HostProvider::RemoteMedia(m)) if m.is_disconnected() => {
                    let over_btn = res
                        .window_ray_hit
                        .filter(|(w, _)| *w == win_id)
                        .is_some_and(|(_, local)| {
                            let th = self
                                .wm
                                .windows
                                .get(&win_id)
                                .filter(|w| !w.flags.fullscreen)
                                .map_or(0.0, |_| titlebar_height);
                            m.cursor_hint_at(local.x, (local.y - th).max(0.0))
                        });
                    if over_btn {
                        CursorIcon::Pointer
                    } else {
                        CursorIcon::Default
                    }
                }
                Some(
                    HostProvider::Wayland(_)
                    | HostProvider::ExternalRing(_)
                    | HostProvider::RemoteStream(_)
                    | HostProvider::RemoteMedia(_),
                ) => {
                    pane_cursor = self.pane_cursor_for(sid);
                    CursorIcon::Default
                }
                _ => CursorIcon::Default,
            }
        } else {
            CursorIcon::Default
        };
        if let Some((ref scope, hash_override, ref cursor)) = pane_cursor {
            let _ =
                self.set_output_pane_cursor(event_loop, output_id, scope, cursor, hash_override);
        } else {
            self.set_output_cursor(output_id, icon);
        }
        if !res.surface_events.is_empty() {
            // `route_surface_events` drains terminal side effects (including selection drags) and
            // marks redraw only when visible state actually mutated; passive cursor travel over an
            // idle terminal triggers zero redundant compositor frames.
            self.route_surface_events(res.surface_events);
        }
    }

    /// Look up the unified `(scope, optional_hash_override, PaneCursor)` for `sid` across all
    /// cursor-capable providers (`Wayland`, `ExternalRing`, `RemoteStream`, live `RemoteMedia`).
    pub(in crate::app) fn pane_cursor_for(
        &self,
        sid: glyph_wm::SurfaceId,
    ) -> Option<(String, Option<u64>, glyph_port::PaneCursor)> {
        match self.providers.get(&sid)? {
            HostProvider::Wayland(w) => {
                let cid = w.client_id();
                let cursor = self.wayland_cursors.get(&cid)?.clone();
                Some((format!("wl:{}", cid.0), None, cursor))
            }
            HostProvider::ExternalRing(r) => {
                let cursor = r.pane_cursor()?.clone();
                Some((format!("ring:{}", sid.0), None, cursor))
            }
            HostProvider::RemoteStream(r) => {
                let cursor = r.pane_cursor()?.clone();
                Some((format!("remote:{}", sid.0), None, cursor))
            }
            HostProvider::RemoteMedia(m) if !m.is_disconnected() => {
                let cursor = m.pane_cursor()?.clone();
                let host = m.remote_host().unwrap_or("").to_owned();
                let hash = m.cursor_shape().map(|s| s.hash);
                Some((host, hash, cursor))
            }
            _ => None,
        }
    }

    /// Resolve whether `sid` is currently the hovered pane surface on an active output (not
    /// mid-drag, not under a local overlay, and not showing a local resize/grab cursor).
    pub(in crate::app) fn resolve_hovered_pane_cursor(
        &self,
        sid: glyph_wm::SurfaceId,
    ) -> Option<(OutputId, String, Option<u64>, glyph_port::PaneCursor)> {
        if self.drag.is_active()
            || self.palette.is_open()
            || self.spawn_modal.is_open()
            || self.context_menu.is_open()
        {
            return None;
        }
        if !matches!(
            self.pointer_router.hovered(),
            Some(HoverOwner::WindowSurface(_, hsid)) if hsid == sid
        ) {
            return None;
        }
        let output_id = self.shown_output_of_surface(sid)?;
        let overlay_open_here = self.active_overlay_output() == Some(output_id)
            && (self.viewer.is_open() || self.guide.is_open() || self.settings.is_open());
        if overlay_open_here {
            return None;
        }
        if self.pointer_output.is_some_and(|pout| pout != output_id) {
            return None;
        }
        if let Some(out) = self.outputs.get(&output_id) {
            if matches!(
                out.cursor,
                Some(
                    CursorIcon::EwResize
                        | CursorIcon::NsResize
                        | CursorIcon::NwseResize
                        | CursorIcon::NeswResize
                        | CursorIcon::Grab
                        | CursorIcon::Grabbing
                )
            ) {
                return None;
            }
        }
        let (scope, hash_override, cursor) = self.pane_cursor_for(sid)?;
        Some((output_id, scope, hash_override, cursor))
    }

    /// Immediately apply a newly arrived cursor on the hovered output for `sid` (covering
    /// `Wayland`, `ExternalRing`, `RemoteStream`, and `RemoteMedia`) without waiting for the next
    /// `CursorMoved` event.
    pub(in crate::app) fn refresh_hovered_pane_cursor(
        &mut self,
        event_loop: Option<&ActiveEventLoop>,
        sid: glyph_wm::SurfaceId,
    ) -> bool {
        let Some((output_id, scope, hash_override, cursor)) = self.resolve_hovered_pane_cursor(sid)
        else {
            return false;
        };
        self.set_output_pane_cursor(event_loop, output_id, &scope, &cursor, hash_override)
    }

    /// Refresh the hovered output's cursor if the currently hovered Wayland surface belongs to
    /// `client`.
    pub(in crate::app) fn refresh_hovered_wayland_client_cursor(
        &mut self,
        event_loop: Option<&ActiveEventLoop>,
        client: glyph_wayland::ClientId,
    ) -> bool {
        let hovered_sid = match self.pointer_router.hovered() {
            Some(HoverOwner::WindowSurface(_, sid))
                if matches!(
                    self.providers.get(&sid),
                    Some(HostProvider::Wayland(w)) if w.client_id() == client
                ) =>
            {
                Some(sid)
            }
            _ => None,
        };
        hovered_sid.is_some_and(|sid| self.refresh_hovered_pane_cursor(event_loop, sid))
    }

    pub(in crate::app) fn on_mouse_button(
        &mut self,
        event_loop: Option<&ActiveEventLoop>,
        output_id: OutputId,
        window_id: WinitWindowId,
        pressed: bool,
        btn: MouseButton,
    ) {
        self.pointer_output = Some(output_id);
        let left = btn == MouseButton::Left;
        if left {
            self.left_mouse_down = pressed;
        }
        if pressed {
            self.dismiss_transient_notice_on_user_action();
            let dismissing_other_context_menu =
                self.context_menu.is_open() && self.context_menu.output() != Some(output_id);
            if !dismissing_other_context_menu && self.wm.seat.active_output != Some(output_id) {
                self.wm.dispatch(WmAction::FocusOutput(output_id));
                self.drain_wm_effects();
            }
        }
        let pt = self
            .cursor_pos
            .get(&window_id)
            .copied()
            .unwrap_or(Vec2::ZERO);
        let mut stages = route_button(&self.button_view(output_id, pt, pressed, btn));
        let mut next = 0;
        while let Some(&stage) = stages.get(next) {
            if self.apply_button_stage(event_loop, output_id, pt, pressed, btn, stage) {
                self.sync_macos_option_as_alt();
                return;
            }
            next += 1;
            if stage == ButtonStage::SettingsPress {
                // A press Settings declines can still apply its result (a click outside commits an
                // edit, which may change the title bar height and so what lies under the
                // pointer): route the rest of the press against the state that leaves.
                stages = route_button(&self.button_view(output_id, pt, pressed, btn));
                stages.retain(|s| {
                    !matches!(
                        s,
                        ButtonStage::ViewerPress
                            | ButtonStage::GuidePress
                            | ButtonStage::SettingsPress
                    )
                });
                next = 0;
            }
        }
        self.sync_macos_option_as_alt();
    }

    fn button_view(
        &self,
        output_id: OutputId,
        pt: Vec2,
        pressed: bool,
        btn: MouseButton,
    ) -> ButtonView {
        let mods = self.modifiers.modifiers();
        let left = btn == MouseButton::Left;
        let right = btn == MouseButton::Right;
        // Only a right press can open the menu: look under the pointer for it alone.
        let spot = (pressed && right && !self.context_menu.is_open())
            .then(|| self.context_spot(output_id, pt))
            .flatten();
        ButtonView {
            pressed,
            left,
            right,
            context_menu_open: self.context_menu.is_open(),
            context_release_captured: self.context_capture == Some(btn),
            wm_chord: wm_chord_held(mods, self.keybinds.wm_mod()),
            over_title_bar: matches!(spot, Some(ContextSpot::TitleBar(_))),
            over_terminal_body: matches!(spot, Some(ContextSpot::TerminalBody { .. })),
            terminal_reports_mouse: matches!(
                spot,
                Some(ContextSpot::TerminalBody {
                    reports_mouse: true,
                    ..
                })
            ),
            alt: mods.alt,
            shift: mods.shift,
            super_key: mods.super_key,
            palette_open: self.palette_open_on(output_id),
            spawn_modal_open: self.spawn_modal_open_on(output_id),
            viewer_here: self.viewer_open_on(output_id),
            guide_here: self.guide_open_on(output_id),
            settings_here: self.settings_open_on(output_id),
            overlay_captured: self.template_pointer_captured
                || self.perf_hud_pointer_captured
                || self.empty_cue_pointer_captured
                || self.spawn_modal_pointer_captured,
            link_click_captured: self.link_click_captured,
            link_click_candidate: pressed && left && self.link_modifier_held(),
            dock_pointer_active: self
                .dock_for(output_id)
                .is_some_and(crate::dock::DockController::is_pointer_active),
            over_template: self.template_hit(output_id, pt).is_some(),
            over_perf_hud: self.perf_hud_hit(output_id, pt).is_some(),
            over_empty_cue_button: pressed
                && left
                && self.empty_viewport_cue_hit(output_id, pt).is_some(),
            orbiting: self.alt_orbit_drag.is_some(),
            window_dragging: self.drag.is_active(),
            over_popup: self.over_popup(output_id, pt),
            has_screen: self.screens.get(output_id).is_some(),
            captured_surface: self.pointer_targets_captured_surface(
                output_id,
                pt,
                !pressed && self.captured_buttons.contains(&btn),
            ),
        }
    }

    /// Whether a Wayland popup is under `pt` on `output_id`.
    fn over_popup(&self, output_id: OutputId, pt: Vec2) -> bool {
        let Some(screen) = self.screens.get(output_id) else {
            return false;
        };
        let popups = self.active_popup_hit_regions(output_id);
        hit_popup_region(
            pt,
            screen.logical_size,
            &screen.camera,
            &self.wm,
            &popups,
            self.live_config.theme.titlebar_height,
        )
        .is_some()
    }

    /// Which empty-viewport action button `pt` hits (`+ Terminal` or `+ Agent`), if any.
    fn empty_viewport_cue_hit(&self, output_id: OutputId, pt: Vec2) -> Option<&'static str> {
        let (rect, dl) = self
            .outputs
            .get(&output_id)
            .and_then(|o| o.empty_viewport_cue.as_ref())?;
        if !rect.contains(pt) {
            return None;
        }
        match dl.hit_test(pt.x - rect.x, pt.y - rect.y) {
            Some(glyph_ui::EMPTY_VIEWPORT_SPAWN_HIT_ID) => {
                Some(glyph_ui::EMPTY_VIEWPORT_SPAWN_HIT_ID)
            }
            Some(glyph_ui::EMPTY_VIEWPORT_SPAWN_AGENT_HIT_ID) => {
                Some(glyph_ui::EMPTY_VIEWPORT_SPAWN_AGENT_HIT_ID)
            }
            _ => None,
        }
    }

    /// The PerfHud under `pt`: `Some(true)` over its close button, `Some(false)` over the card.
    fn perf_hud_hit(&self, output_id: OutputId, pt: Vec2) -> Option<bool> {
        if !self.debug_overlay.perf_hud {
            return None;
        }
        let perf_dl = self.outputs.get(&output_id)?.perf_hud.as_ref()?;
        let close = perf_dl.hit_test(pt.x, pt.y) == Some("close_perf_hud");
        let in_card = perf_dl.rects.first().is_some_and(|r| {
            pt.x >= r.rect[0]
                && pt.x <= r.rect[0] + r.rect[2]
                && pt.y >= r.rect[1]
                && pt.y <= r.rect[1] + r.rect[3]
        });
        (close || in_card).then_some(close)
    }

    /// Offer a button event to one receiver; `true` when it took it.
    fn apply_button_stage(
        &mut self,
        event_loop: Option<&ActiveEventLoop>,
        output_id: OutputId,
        pt: Vec2,
        pressed: bool,
        btn: MouseButton,
        stage: ButtonStage,
    ) -> bool {
        let left_press = pressed && btn == MouseButton::Left;
        match stage {
            ButtonStage::Palette => {
                self.palette_button(event_loop, output_id, pt, left_press, pressed);
                true
            }
            ButtonStage::SpawnModal => {
                if pressed {
                    if btn == MouseButton::Left {
                        self.spawn_modal_pointer_captured = true;
                    }
                    self.dismiss_grabbing_popups_except(None);
                    self.leave_hover();
                    let roster = self.fleet.roster();
                    let outcome = self.spawn_modal.handle_mouse_press(pt, btn, &roster);
                    self.apply_spawn_modal_outcome(outcome);
                } else if btn == MouseButton::Left {
                    self.spawn_modal_pointer_captured = false;
                }
                true
            }
            ButtonStage::ContextMenu => {
                self.context_menu_button(output_id, pt, pressed, btn);
                true
            }
            ButtonStage::CapturedSurface => {
                self.captured_button(output_id, pt, pressed, btn);
                true
            }
            ButtonStage::ContextMenuOpen => {
                let window = match self.context_spot(output_id, pt) {
                    Some(
                        ContextSpot::TitleBar(w) | ContextSpot::TerminalBody { window: w, .. },
                    ) => Some(w),
                    None => None,
                };
                if let Some(win) = window {
                    self.context_capture = Some(btn);
                    self.open_context_menu(output_id, pt, MenuTarget::Window(win));
                }
                true
            }
            ButtonStage::ViewerRelease => {
                let consumed = self.viewer.handle_mouse_release(btn);
                if consumed {
                    self.set_output_cursor(output_id, CursorIcon::Default);
                }
                consumed
            }
            ButtonStage::GuideRelease => {
                let consumed = self.guide.handle_mouse_release(btn);
                if consumed {
                    self.set_output_cursor(output_id, CursorIcon::Default);
                }
                consumed
            }
            ButtonStage::SettingsRelease => {
                let consumed = self.settings.handle_mouse_release(btn);
                if consumed {
                    self.set_output_cursor(output_id, CursorIcon::Default);
                }
                consumed
            }
            ButtonStage::OverlayCaptureRelease => {
                self.template_pointer_captured = false;
                self.perf_hud_pointer_captured = false;
                self.empty_cue_pointer_captured = false;
                self.spawn_modal_pointer_captured = false;
                true
            }
            ButtonStage::TerminalLinkRelease => {
                self.link_click_captured = false;
                true
            }
            ButtonStage::DockRelease => {
                let Some(ev) = self
                    .dock_for_mut(output_id)
                    .map(|dock| dock.on_mouse_release(btn))
                else {
                    return false;
                };
                if ev.consumed {
                    if ev.config_committed {
                        self.commit_dock_config_for(output_id);
                        self.drain_wm_effects();
                    }
                    if let Some(icon) = ev.cursor {
                        self.set_output_cursor(output_id, icon);
                    }
                    if ev.redraw || ev.config_committed {
                        self.screens.mark_redraw(output_id);
                    }
                }
                ev.consumed
            }
            ButtonStage::ViewerPress => self.viewer_press(output_id, pt, btn),
            ButtonStage::GuidePress => self.guide_press(output_id, pt, btn),
            ButtonStage::SettingsPress => self.settings_press(output_id, pt, btn),
            ButtonStage::Template => {
                if let Some((tpl_id, hit_id)) = self.template_hit(output_id, pt) {
                    if left_press {
                        self.press_template(&tpl_id, &hit_id);
                    }
                }
                true
            }
            ButtonStage::PerfHud => {
                if left_press {
                    if self.perf_hud_hit(output_id, pt) == Some(true) {
                        let mut next = self.debug_overlay;
                        next.perf_hud = false;
                        self.set_debug_overlay(next);
                    }
                    // Latched after closing the HUD too, until the matching release, so an
                    // orphan button-up never leaks to a window underneath.
                    self.perf_hud_pointer_captured = true;
                }
                true
            }
            ButtonStage::DockPress => self.dock_press(event_loop, output_id, pt, btn),
            ButtonStage::EmptyViewportCue => {
                self.empty_cue_pointer_captured = true;
                self.dismiss_grabbing_popups_except(None);
                self.leave_hover();
                match self.empty_viewport_cue_hit(output_id, pt) {
                    Some(glyph_ui::EMPTY_VIEWPORT_SPAWN_AGENT_HIT_ID) => {
                        self.open_spawn_modal(Some(output_id), glyph_ui::SpawnMode::Agent, None);
                    }
                    _ => {
                        let _ = self.spawn_terminal(None, None);
                    }
                }
                self.drain_wm_effects();
                self.screens.mark_redraw_all();
                true
            }
            ButtonStage::OrbitStart => {
                self.alt_orbit_drag = Some((output_id, pt));
                true
            }
            ButtonStage::OrbitEnd => {
                self.alt_orbit_drag = None;
                true
            }
            ButtonStage::TerminalLinkClick => self.terminal_link_click(output_id, pt),
            ButtonStage::DragPress => self.drag_press(output_id, pt, btn),
            ButtonStage::DragRelease => self.drag_release(output_id, pt, btn),
            ButtonStage::Router => {
                self.router_button(output_id, pt, pressed, btn);
                true
            }
        }
    }

    /// The palette is modal: a press dismisses grabbing popups, and a left press clicks the
    /// palette card (or, outside it, closes the palette).
    fn palette_button(
        &mut self,
        event_loop: Option<&ActiveEventLoop>,
        output_id: OutputId,
        pt: Vec2,
        left_press: bool,
        pressed: bool,
    ) {
        if pressed {
            self.dismiss_grabbing_popups_except(None);
        }
        if !left_press {
            return;
        }
        let palette_layer = self.palette_layer;
        let hit = output::hit_regions(&self.outputs, output_id)
            .iter()
            .find(|r| r.layer_id == palette_layer)
            .map(|r| {
                (
                    r.rect.contains(pt),
                    r.draw_list
                        .hit_test(pt.x - r.rect.x, pt.y - r.rect.y)
                        .map(str::to_owned),
                )
            });
        let outcome = match hit {
            Some((true, Some(id))) => self.palette.click_hit(&id),
            Some((true, None)) | None => PaletteOutcome::Ignored,
            // A click outside the rendered layer dismisses the palette.
            Some((false, _)) => {
                self.close_palette();
                PaletteOutcome::Closed
            }
        };
        self.apply_palette_outcome(event_loop, output_id, outcome);
    }

    fn palette_motion(&mut self, output_id: OutputId, pt: Vec2) {
        self.leave_hover();
        let palette_layer = self.palette_layer;
        let hit_id = output::hit_regions(&self.outputs, output_id)
            .iter()
            .find(|r| r.layer_id == palette_layer && r.rect.contains(pt))
            .and_then(|r| {
                r.draw_list
                    .hit_test(pt.x - r.rect.x, pt.y - r.rect.y)
                    .map(str::to_owned)
            });
        let (changed, cursor) = self.palette.on_pointer_move(pt, hit_id.as_deref());
        self.set_output_cursor(output_id, cursor);
        if changed {
            self.screens.mark_redraw(output_id);
        }
    }

    fn palette_wheel(&mut self, output_id: OutputId, delta: MouseScrollDelta) -> bool {
        let scale = self
            .screens
            .get(output_id)
            .map_or(1.0, |s| s.scale_factor.max(0.5));
        if let Some(viewport) = self.screens.get(output_id).map(|s| s.logical_size) {
            self.palette.sync_layout(
                viewport,
                (
                    self.live_config.palette.width,
                    self.live_config.palette.height,
                ),
                &self.live_config.theme,
            );
        }
        let moved = match crate::input::VerticalWheel::from_winit(delta, scale) {
            crate::input::VerticalWheel::Pixels(dy) => self.palette.on_pixel_scroll(dy),
            crate::input::VerticalWheel::Lines(lines) => {
                self.palette.on_line_scroll(lines, Instant::now())
            }
        };
        if moved {
            self.screens.mark_redraw(output_id);
        }
        // Always consume wheel while palette is open so windows underneath never scroll.
        true
    }

    /// Offer a press to the floating File Viewer modal; `true` when it took it.
    fn viewer_press(&mut self, output_id: OutputId, pt: Vec2, btn: MouseButton) -> bool {
        let Some(viewport) = self.screens.get(output_id).map(|s| s.logical_size) else {
            return false;
        };
        if let Some(aspect) = self
            .compositor
            .as_ref()
            .and_then(|c| c.font())
            .map(|f| f.aspect)
        {
            self.viewer.set_char_aspect(aspect);
        }
        let (consumed, outcome) =
            self.viewer
                .handle_mouse_press(pt, viewport, btn, &self.live_config.theme);
        if consumed {
            self.dismiss_grabbing_popups_except(None);
            self.leave_hover();
            if self.settings.yield_to_overlay() {
                self.screens.mark_redraw_all();
            }
            if self.guide.on_blur() {
                self.screens.mark_redraw_all();
            }
            if self.viewer.is_dragging() {
                self.set_output_cursor(output_id, CursorIcon::Grabbing);
            }
            self.apply_viewer_outcome(output_id, outcome);
            return true;
        }
        if outcome != crate::viewer::ViewerOutcome::Ignored {
            self.apply_viewer_outcome(output_id, outcome);
        }
        false
    }

    /// Offer a press to the floating Guide window; `true` when it took it.
    fn guide_press(&mut self, output_id: OutputId, pt: Vec2, btn: MouseButton) -> bool {
        let Some(viewport) = self.screens.get(output_id).map(|s| s.logical_size) else {
            return false;
        };
        if let Some(aspect) = self
            .compositor
            .as_ref()
            .and_then(|c| c.font())
            .map(|f| f.aspect)
        {
            self.guide.set_char_aspect(aspect);
        }
        let (consumed, outcome) =
            self.guide
                .handle_mouse_press(pt, viewport, btn, &self.live_config.theme);
        if consumed {
            self.dismiss_grabbing_popups_except(None);
            self.leave_hover();
            if self.settings.yield_to_overlay() {
                self.screens.mark_redraw_all();
            }
            if self.guide.is_dragging() {
                self.set_output_cursor(output_id, CursorIcon::Grabbing);
            }
            self.apply_guide_outcome(output_id, outcome);
            return true;
        }
        if outcome != crate::guide::GuideOutcome::Ignored {
            self.apply_guide_outcome(output_id, outcome);
        }
        false
    }

    /// Offer a press to the Settings window; `true` when it took it. An outcome it reports
    /// without taking the press still applies.
    fn settings_press(&mut self, output_id: OutputId, pt: Vec2, btn: MouseButton) -> bool {
        let Some(viewport) = self.screens.get(output_id).map(|s| s.logical_size) else {
            return false;
        };
        let mods = self.modifiers.modifiers();
        let (consumed, outcome) = self.settings.handle_mouse_press(
            pt,
            viewport,
            btn,
            mods,
            &self.live_config,
            &self.keybinds,
            &self.live_config.theme,
            self.config_path.as_deref(),
        );
        if consumed {
            self.dismiss_grabbing_popups_except(None);
            self.leave_hover();
            if self.settings.is_dragging() {
                self.set_output_cursor(output_id, CursorIcon::Grabbing);
            }
            self.apply_settings_outcome(outcome);
            return true;
        }
        if outcome != SettingsOutcome::Ignored {
            self.apply_settings_outcome(outcome);
        }
        false
    }

    /// Offer a press to the dock; `true` when it took it.
    fn dock_press(
        &mut self,
        event_loop: Option<&ActiveEventLoop>,
        output_id: OutputId,
        pt: Vec2,
        btn: MouseButton,
    ) -> bool {
        let dock_viewport = self
            .screens
            .get(output_id)
            .map_or((1600.0, 1000.0), |s| s.logical_size);
        let ev = {
            let Some(out) = self.outputs.get_mut(&output_id) else {
                return false;
            };
            let (rect, dl) = out
                .dock_region()
                .map(|r| (r.rect, std::sync::Arc::clone(&r.draw_list)))
                .unzip();
            out.dock
                .on_mouse_press(output_id, pt, dock_viewport, rect, dl.as_deref(), btn)
        };
        if !ev.consumed {
            return false;
        }
        self.dismiss_grabbing_popups_except(None);
        self.leave_hover();
        // A right-click on a terminal or window row opens the menu; its release is the menu's,
        // so the dock lets go of the press it captured.
        let (menus, actions): (Vec<_>, Vec<_>) = ev
            .actions
            .into_iter()
            .partition(|a| matches!(a, DockAction::ContextMenu(_)));
        if let Some(DockAction::ContextMenu(target)) = menus.into_iter().next() {
            if let Some(dock) = self.dock_for_mut(output_id) {
                let _ = dock.clear_interaction();
            }
            self.context_capture = Some(btn);
            self.open_context_menu(output_id, pt, target);
        }
        self.apply_dock_actions(
            event_loop,
            output_id,
            actions,
            ev.config_mutated,
            ev.config_committed,
        );
        if let Some(icon) = ev.cursor {
            self.set_output_cursor(output_id, icon);
        }
        self.drain_wm_effects();
        self.screens.mark_redraw(output_id);
        true
    }

    /// Offer a press to window move/resize; `true` when it started one.
    pub(in crate::app) fn drag_press(
        &mut self,
        output_id: OutputId,
        pt: Vec2,
        btn: MouseButton,
    ) -> bool {
        let Some((viewport, camera)) = self
            .screens
            .get(output_id)
            .map(|s| (s.logical_size, s.camera))
        else {
            return false;
        };
        let mods = self.modifiers.modifiers();
        let hud = output::hit_regions(&self.outputs, output_id);
        let ev = self.drag.on_mouse_press(
            output_id,
            pt,
            viewport,
            &camera,
            &self.wm,
            hud,
            &self.window_titlebars,
            self.live_config.theme.titlebar_height,
            btn,
            mods,
            self.keybinds.wm_mod(),
        );
        if !ev.consumed {
            return false;
        }
        self.dismiss_grabbing_popups_except(None);
        self.leave_hover();
        for action in ev.actions {
            self.dispatch_wm_action(action);
        }
        self.drain_wm_effects();
        self.set_output_cursor(output_id, ev.cursor.to_winit_cursor());
        self.screens.mark_redraw_all();
        true
    }

    /// Offer a release to the window move/resize under way; `true` when it ended it.
    fn drag_release(&mut self, output_id: OutputId, pt: Vec2, btn: MouseButton) -> bool {
        let Some((viewport, camera)) = self
            .screens
            .get(output_id)
            .map(|s| (s.logical_size, s.camera))
        else {
            return false;
        };
        let ev = self
            .drag
            .on_mouse_release(output_id, pt, viewport, &camera, &self.wm, btn);
        if !ev.consumed {
            return false;
        }
        for action in ev.actions {
            self.dispatch_wm_action(action);
        }
        self.drain_wm_effects();
        self.set_output_cursor(output_id, ev.cursor.to_winit_cursor());
        self.screens.mark_redraw_all();
        true
    }

    /// Popups, windows, title bars and the canvas: focus, WM actions and surface input.
    pub(in crate::app) fn router_button(
        &mut self,
        output_id: OutputId,
        pt: Vec2,
        pressed: bool,
        btn: MouseButton,
    ) {
        let Some((viewport, camera)) = self.output_view(output_id) else {
            return;
        };
        let popups = self.active_popup_hit_regions(output_id);
        let hud = output::hit_regions(&self.outputs, output_id);
        let mods = self.modifiers.modifiers();
        let res = self.pointer_router.route_button_with_popups(
            output_id,
            pt,
            viewport,
            &camera,
            &self.wm,
            hud,
            &popups,
            &self.window_titlebars,
            self.live_config.theme.titlebar_height,
            btn,
            pressed,
            mods,
        );
        if pressed {
            // Dismiss any grabbing Wayland popup when the user clicks outside its surface
            // (empty workspace, HUD, titlebar, or a different window).
            let hit_surface = match self.pointer_router.hovered() {
                Some(HoverOwner::WindowSurface(_, sid)) => Some(sid),
                _ => None,
            };
            self.dismiss_grabbing_popups_except(hit_surface);
        }
        let minimap_click_hit = if pressed && btn == MouseButton::Left {
            self.outputs.get(&output_id).and_then(|o| {
                (self.pointer_router.hovered() == Some(HoverOwner::HudLayer(o.hud.minimap)))
                    .then(|| {
                        o.hit_regions
                            .iter()
                            .find(|r| r.layer_id == o.hud.minimap)
                            .and_then(|r| r.draw_list.hit_test(pt.x - r.rect.x, pt.y - r.rect.y))
                            .map(str::to_owned)
                    })
                    .flatten()
            })
        } else {
            None
        };
        if let Some(hit_id) = minimap_click_hit {
            self.route_surface_events(res.surface_events);
            if !self.handle_minimap_hit_click(output_id, &hit_id) {
                self.drain_wm_effects();
                self.screens.mark_redraw(output_id);
            }
            return;
        }
        if let Some(win_id) = res.focus_window {
            self.wm.dispatch(WmAction::FocusWindow(win_id));
        } else if pressed
            && btn == MouseButton::Left
            && res.surface_events.is_empty()
            && res.wm_action.is_none()
            && self.pointer_router.hovered().is_none()
            && (self.wm.outputs.get(&output_id).is_some_and(|o| o.overview)
                || self.wm.projection == CameraProjection::Perspective)
        {
            if let Some(ws_id) = self.hit_test_world_empty_slot(output_id, pt) {
                if let Some(out_state) = self.outputs.get_mut(&output_id) {
                    out_state.overview_hovered_empty_ws = None;
                }
                self.dispatch_wm_action(WmAction::SwitchWorkspace(ws_id));
                if let Some(fit_all) = self
                    .wm
                    .outputs
                    .get(&output_id)
                    .filter(|o| o.overview)
                    .map(|o| o.overview_fit_all)
                {
                    self.dispatch_wm_action(if fit_all {
                        WmAction::ToggleFitAllOverview
                    } else {
                        WmAction::ToggleOverview
                    });
                }
            }
        }
        if let Some((hit_win, hit_id)) = res.titlebar_hit_id {
            if let Some(rest) = hit_id.strip_prefix(glyph_ui::TITLEBAR_ZCHAT_HIT_PREFIX) {
                let target_win = rest
                    .parse::<u64>()
                    .map(glyph_wm::WindowId)
                    .unwrap_or(hit_win);
                let _ = self.open_or_flip_agent_chat_for_window(target_win, true);
            } else if let Some(rest) = hit_id
                .strip_prefix(glyph_ui::TITLEBAR_ZPOP_HIT_PREFIX)
                .or_else(|| hit_id.strip_prefix(glyph_ui::TITLEBAR_ZRESTACK_HIT_PREFIX))
            {
                let target_win = rest
                    .parse::<u64>()
                    .map(glyph_wm::WindowId)
                    .unwrap_or(hit_win);
                if self.wm.seat.keyboard_focus != Some(target_win) {
                    self.focus_and_raise(target_win);
                    self.drain_wm_effects();
                }
                self.dispatch_wm_action(WmAction::ToggleZStackPopOut);
            }
        }
        if let Some(action) = res.wm_action {
            self.dispatch_wm_action(action);
        }
        self.route_surface_events(res.surface_events);
        self.drain_wm_effects();
        self.screens.mark_redraw(output_id);
    }

    pub(super) fn on_wheel(
        &mut self,
        output_id: OutputId,
        window_id: WinitWindowId,
        delta: MouseScrollDelta,
    ) {
        self.clear_hovered_terminal_link();
        let scale = self
            .screens
            .get(output_id)
            .map(|s| s.scale_factor)
            .or_else(|| self.wm.outputs.get(&output_id).map(|o| o.scale_factor))
            .unwrap_or(1.0);
        let (dx, dy) = crate::input::logical_scroll_delta(delta, scale);
        let pt = self
            .cursor_pos
            .get(&window_id)
            .copied()
            .unwrap_or(Vec2::ZERO);
        let view = WheelView {
            palette_open: self.palette_open_on(output_id),
            spawn_modal_open: self.spawn_modal_open_on(output_id),
            context_menu_open: self.context_menu.is_open()
                && self.context_menu.output() == Some(output_id),
            viewer_here: self.viewer_open_on(output_id),
            guide_here: self.guide_open_on(output_id),
            settings_here: self.settings_open_on(output_id),
            alt: self.modifiers.alt_key(),
            has_screen: self.screens.get(output_id).is_some(),
            captured_surface: self.pointer_targets_captured_surface(output_id, pt, false),
        };
        for stage in route_wheel(&view) {
            let consumed = match stage {
                WheelStage::Palette => self.palette_wheel(output_id, delta),
                WheelStage::CapturedSurface => {
                    self.captured_wheel(output_id, pt, dx, dy);
                    true
                }
                WheelStage::Viewer => self.viewer_wheel(output_id, pt, delta),
                WheelStage::Guide => self.guide_wheel(output_id, pt, delta),
                WheelStage::Settings => self.settings_wheel(output_id, pt, delta),
                WheelStage::Dock => self.dock_wheel(output_id, pt, delta),
                WheelStage::AltZoom => {
                    self.alt_zoom(output_id, dy);
                    true
                }
                WheelStage::Router => {
                    self.router_wheel(output_id, pt, dx, dy);
                    true
                }
            };
            if consumed {
                return;
            }
        }
    }

    fn viewer_wheel(&mut self, output_id: OutputId, pt: Vec2, delta: MouseScrollDelta) -> bool {
        let Some((viewport, scale)) = self
            .screens
            .get(output_id)
            .map(|s| (s.logical_size, s.scale_factor))
        else {
            return false;
        };
        let wheel = crate::input::VerticalWheel::from_winit(delta, scale);
        let (consumed, redraw) =
            self.viewer
                .handle_scroll(pt, viewport, wheel, Instant::now(), &self.live_config.theme);
        if consumed && redraw {
            self.screens.mark_redraw(output_id);
        }
        consumed
    }

    fn guide_wheel(&mut self, output_id: OutputId, pt: Vec2, delta: MouseScrollDelta) -> bool {
        let Some((viewport, scale)) = self
            .screens
            .get(output_id)
            .map(|s| (s.logical_size, s.scale_factor))
        else {
            return false;
        };
        let wheel = crate::input::VerticalWheel::from_winit(delta, scale);
        let (consumed, redraw) =
            self.guide
                .handle_scroll(pt, viewport, wheel, Instant::now(), &self.live_config.theme);
        if consumed && redraw {
            self.screens.mark_redraw(output_id);
        }
        consumed
    }

    fn settings_wheel(&mut self, output_id: OutputId, pt: Vec2, delta: MouseScrollDelta) -> bool {
        let Some((viewport, scale)) = self
            .screens
            .get(output_id)
            .map(|s| (s.logical_size, s.scale_factor))
        else {
            return false;
        };
        let wheel = crate::input::VerticalWheel::from_winit(delta, scale);
        let (consumed, redraw) = self.settings.handle_scroll(
            pt,
            viewport,
            wheel,
            Instant::now(),
            &self.live_config,
            &self.keybinds,
            &self.live_config.theme,
        );
        if consumed && redraw {
            self.screens.mark_redraw(output_id);
        }
        consumed
    }

    fn dock_wheel(&mut self, output_id: OutputId, pt: Vec2, delta: MouseScrollDelta) -> bool {
        let scale = self.screens.get(output_id).map_or(1.0, |s| s.scale_factor);
        let wheel = crate::input::VerticalWheel::from_winit(delta, scale);
        let (consumed, moved) = {
            let Some(out) = self.outputs.get_mut(&output_id) else {
                return false;
            };
            let bounds = out.dock_scroll_bounds;
            let (rect, dl) = out
                .dock_region()
                .map(|r| (r.rect, std::sync::Arc::clone(&r.draw_list)))
                .unzip();
            out.dock
                .on_mouse_wheel_in_dock(pt, rect, dl.as_deref(), wheel, Instant::now(), bounds)
        };
        if consumed && moved {
            self.screens.mark_redraw(output_id);
        }
        consumed
    }

    /// Alt+wheel zooms the perspective camera's distance (and leaves a fit-all overview).
    fn alt_zoom(&mut self, output_id: OutputId, dy: f32) {
        if self.wm.projection == CameraProjection::Perspective {
            if let Some(out) = self.outputs.get_mut(&output_id) {
                out.user_orbited_3d = true;
            }
            if self
                .wm
                .outputs
                .get(&output_id)
                .is_some_and(|o| o.overview && o.overview_fit_all)
            {
                self.wm.dispatch(WmAction::ToggleFitAllOverview);
                self.drain_wm_effects();
            }
        }
        if let Some(scr) = self.screens.get_mut(output_id) {
            let factor = (1.0 - dy * 0.08).clamp(0.5, 1.5);
            scr.target_camera.distance =
                (scr.target_camera.distance * factor).clamp(150.0, 12_000.0);
        }
        self.screens.mark_redraw(output_id);
    }

    fn router_wheel(&mut self, output_id: OutputId, pt: Vec2, dx: f32, dy: f32) {
        self.clear_hovered_terminal_link();
        let Some((viewport, camera)) = self.output_view(output_id) else {
            return;
        };
        let popups = self.active_popup_hit_regions(output_id);
        let hud = output::hit_regions(&self.outputs, output_id);
        let mods = self.modifiers.modifiers();
        if let Some(ev) = self.pointer_router.route_scroll_with_popups(
            output_id,
            pt,
            viewport,
            &camera,
            &self.wm,
            hud,
            &popups,
            self.live_config.theme.titlebar_height,
            dx,
            dy,
            mods,
        ) {
            self.route_surface_events(vec![ev]);
            self.screens.mark_redraw(output_id);
        }
    }

    /// Whether a pointer event at `pt` on `output_id` belongs directly to the captured `desk://`
    /// stream: always true when fullscreen-captured, relative-locked, or `force_held` (e.g. an
    /// active multi-button chord dragged outside tiled bounds); otherwise true when `pt` lands
    /// inside the captured window's body.
    fn pointer_targets_captured_surface(
        &self,
        output_id: OutputId,
        pt: Vec2,
        force_held: bool,
    ) -> bool {
        let Some(cap_win) = self.active_capture_on(output_id) else {
            return false;
        };
        if force_held
            || self.is_fullscreen_captured_on(output_id)
            || self.is_relative_mouse_locked_on(output_id)
        {
            return true;
        }
        let Some(cap_sid) = self.wm.windows.get(&cap_win).map(|w| w.surface) else {
            return false;
        };
        let Some((viewport, camera)) = self.output_view(output_id) else {
            return false;
        };
        let popups = self.active_popup_hit_regions(output_id);
        let hud = output::hit_regions(&self.outputs, output_id);
        self.pointer_router.is_over_window_surface(
            output_id,
            pt,
            viewport,
            &camera,
            &self.wm,
            hud,
            &popups,
            self.live_config.theme.titlebar_height,
            cap_win,
            cap_sid,
        )
    }

    fn captured_local_pos(&mut self, output_id: OutputId, win_id: WindowId, pt: Vec2) -> Vec2 {
        if let Some((viewport, camera)) = self.output_view(output_id) {
            if let Some(local) = self.pointer_router.project_onto_window_content(
                pt,
                viewport,
                &camera,
                &self.wm,
                self.live_config.theme.titlebar_height,
                win_id,
            ) {
                self.last_captured_local_pos = local;
                return local;
            }
        }
        self.last_captured_local_pos
    }

    fn captured_motion(
        &mut self,
        event_loop: Option<&ActiveEventLoop>,
        output_id: OutputId,
        pt: Vec2,
    ) {
        if self.is_relative_mouse_locked_on(output_id) {
            return;
        }
        let Some(cap_win) = self.active_capture_on(output_id) else {
            return;
        };
        let Some(cap_sid) = self.wm.windows.get(&cap_win).map(|w| w.surface) else {
            return;
        };
        let local = self.captured_local_pos(output_id, cap_win, pt);
        let mods = self.modifiers.modifiers();
        self.route_surface_events(vec![(
            cap_sid,
            glyph_port::SurfaceInput::PointerMotion {
                x: local.x,
                y: local.y,
                mods,
            },
        )]);
        if let Some(HostProvider::RemoteMedia(media)) = self.providers.get(&cap_sid) {
            if let (Some(host), Some(shape)) = (media.remote_host(), media.cursor_shape()) {
                let host = host.to_owned();
                let shape = shape.clone();
                let _ = self.set_output_remote_cursor(event_loop, output_id, &host, &shape);
            }
        }
    }

    fn captured_button(&mut self, output_id: OutputId, pt: Vec2, pressed: bool, btn: MouseButton) {
        let Some(cap_win) = self.active_capture_on(output_id) else {
            return;
        };
        let Some(cap_sid) = self.wm.windows.get(&cap_win).map(|w| w.surface) else {
            return;
        };
        if pressed {
            if !self.captured_buttons.contains(&btn) {
                self.captured_buttons.push(btn);
            }
            self.dismiss_capture_banner_on_discrete_input(output_id);
        } else {
            self.captured_buttons.retain(|&b| b != btn);
        }
        let local = if self.is_relative_mouse_locked_on(output_id) {
            self.last_captured_local_pos
        } else {
            self.captured_local_pos(output_id, cap_win, pt)
        };
        let mods = self.modifiers.modifiers();
        self.route_surface_events(vec![(
            cap_sid,
            glyph_port::SurfaceInput::PointerButton {
                button: btn,
                pressed,
                x: local.x,
                y: local.y,
                mods,
            },
        )]);
        self.screens.mark_redraw(output_id);
    }

    fn captured_wheel(&mut self, output_id: OutputId, pt: Vec2, dx: f32, dy: f32) {
        let Some(cap_win) = self.active_capture_on(output_id) else {
            return;
        };
        let Some(cap_sid) = self.wm.windows.get(&cap_win).map(|w| w.surface) else {
            return;
        };
        self.dismiss_capture_banner_on_discrete_input(output_id);
        let local = if self.is_relative_mouse_locked_on(output_id) {
            self.last_captured_local_pos
        } else {
            self.captured_local_pos(output_id, cap_win, pt)
        };
        let mods = self.modifiers.modifiers();
        self.route_surface_events(vec![(
            cap_sid,
            glyph_port::SurfaceInput::Scroll {
                dx,
                dy,
                x: local.x,
                y: local.y,
                mods,
            },
        )]);
        self.screens.mark_redraw(output_id);
    }
}

#[cfg(test)]
mod t700_pointer_integration_tests {
    use glam::{Vec2, Vec3};
    use glyph_port::MouseButton;
    use glyph_wm::{SplitPlacement, WindowSpec, WmAction, WorkspaceId};

    use crate::app::control::tests::{private_dir, test_app};

    fn project_px(cam: &glyph_compose::StageCamera, world: Vec3, vp: (f32, f32)) -> Vec2 {
        let ndc = cam.view_proj(vp).project_point3(world);
        Vec2::new((ndc.x + 1.0) * 0.5 * vp.0, (1.0 - ndc.y) * 0.5 * vp.1)
    }

    #[test]
    fn titlebar_pin_chip_click_toggles_float_pin_and_body_click_raises_floating_window() {
        let dir = private_dir("t700-float-pin-raise");
        let mut app = test_app(&dir.0);
        let out = *app.wm.outputs.keys().next().expect("output");
        let vp = app.wm.outputs[&out].logical_size;
        app.screens.register_test_camera(out, vp);
        app.install_output_hud_layers(out);
        app.live_config.anim.enabled = false;

        let s1 = app.alloc_surface_id();
        let w1 = app
            .wm
            .open_window_split(
                WindowSpec::new(s1, "flt-back", "term"),
                SplitPlacement::Default,
            )
            .unwrap();
        app.wm.dispatch(WmAction::ToggleFloating);
        app.wm.dispatch(WmAction::MoveFloating {
            window: w1,
            x: 320.0,
            y: 120.0,
        });

        let s2 = app.alloc_surface_id();
        let w2 = app
            .wm
            .open_window_split(
                WindowSpec::new(s2, "flt-front", "term"),
                SplitPlacement::Default,
            )
            .unwrap();
        app.wm.dispatch(WmAction::ToggleFloating);
        app.wm.dispatch(WmAction::MoveFloating {
            window: w2,
            x: 420.0,
            y: 180.0,
        });
        app.drain_wm_effects();
        app.wm.snap_views();
        app.animator.snap_all(&app.wm);
        app.sync_and_snap_camera(out);

        // Prepare frame tables so `window_titlebars` has `titlebar:pin:<w2>`.
        let (prepared, built_huds) = app.run_presentation_forward_pass(out);
        app.store_frame_tables(out, &prepared, &built_huds);

        let ws_id = app.wm.outputs[&out].active_workspace;
        assert_eq!(app.wm.workspaces[&ws_id].floating.last().copied(), Some(w2));
        assert!(!app.wm.windows[&w2].flags.float_pinned);

        // Click `w2`'s FLT/PIN titlebar chip -> toggles `float_pinned` from false to true.
        let pin_hit = app.window_titlebars[&w2]
            .hit_boxes
            .iter()
            .find(|h| h.id == format!("titlebar:pin:{}", w2.0))
            .expect("floating title bar must expose titlebar:pin hit box")
            .rect;
        let (cam, _) = app.screens.test_camera(out).unwrap();
        let w2_origin = app.wm.windows[&w2].pose.translation;
        let pin_world = Vec3::new(
            w2_origin.x + pin_hit[0] + pin_hit[2] * 0.5,
            w2_origin.y - (pin_hit[1] + pin_hit[3] * 0.5),
            w2_origin.z,
        );
        let pin_px = project_px(&cam, pin_world, vp);
        app.router_button(out, pin_px, true, MouseButton::Left);
        assert!(
            app.wm.windows[&w2].flags.float_pinned,
            "clicking titlebar:pin chip must toggle float_pinned on"
        );

        // Click exposed top-left body of background floating window `w1` -> focuses AND raises w1.
        let w1_origin = app.wm.windows[&w1].pose.translation;
        let body_world = Vec3::new(w1_origin.x + 30.0, w1_origin.y - 45.0, w1_origin.z);
        let body_px = project_px(&cam, body_world, vp);
        app.router_button(out, body_px, true, MouseButton::Left);
        assert_eq!(app.wm.seat.keyboard_focus, Some(w1));
        assert_eq!(
            app.wm.workspaces[&ws_id].floating.last().copied(),
            Some(w1),
            "clicking body of background floating window must raise it to top"
        );
    }

    #[test]
    fn overview_empty_slot_hover_and_click_jumps_to_workspace_and_exits_overview() {
        let dir = private_dir("t700-overview-empty-click");
        let mut app = test_app(&dir.0);
        let out = *app.wm.outputs.keys().next().expect("output");
        let vp = app.wm.outputs[&out].logical_size;
        app.screens.register_test_camera(out, vp);
        app.install_output_hud_layers(out);
        app.live_config.anim.enabled = false;

        let s1 = app.alloc_surface_id();
        let _w1 = app
            .wm
            .open_window_split(WindowSpec::new(s1, "root", "term"), SplitPlacement::Default)
            .unwrap();
        app.wm.dispatch(WmAction::ToggleFitAllOverview);
        app.drain_wm_effects();
        app.wm.snap_views();
        app.animator.snap_all(&app.wm);
        app.sync_and_snap_camera(out);

        let (prepared, built_huds) = app.run_presentation_forward_pass(out);
        app.store_frame_tables(out, &prepared, &built_huds);

        let slots = app.collect_world_empty_slots(out, None);
        assert!(!slots.is_empty(), "Overview should expose empty slots");
        let target_slot = slots[0].clone();
        let target_ws = WorkspaceId(target_slot.workspace_id);
        let (cam, _) = app.screens.test_camera(out).unwrap();
        let slot_px = project_px(
            &cam,
            Vec3::new(
                target_slot.origin.x + target_slot.size.0 * 0.5,
                target_slot.origin.y - target_slot.size.1 * 0.5,
                target_slot.origin.z,
            ),
            vp,
        );

        // Hover sets `overview_hovered_empty_ws` and lights up `slot.hovered` for rendering.
        app.hover_motion(None, out, slot_px);
        assert_eq!(app.outputs[&out].overview_hovered_empty_ws, Some(target_ws));
        let hovered_slots =
            app.collect_world_empty_slots(out, app.outputs[&out].overview_hovered_empty_ws);
        assert!(hovered_slots
            .iter()
            .find(|s| s.workspace_id == target_ws.0)
            .is_some_and(|s| s.hovered));

        // Left-click jumps to `target_ws`, exits Overview, and clears hover.
        app.router_button(out, slot_px, true, MouseButton::Left);
        assert_eq!(app.wm.outputs[&out].active_workspace, target_ws);
        assert!(!app.wm.outputs[&out].overview);
        assert_eq!(app.outputs[&out].overview_hovered_empty_ws, None);
    }
}
