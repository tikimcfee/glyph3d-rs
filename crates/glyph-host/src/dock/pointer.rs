//! Pointer hover, click, resize-edge drag, Left <-> Right move drag, and wheel routing for
//! [`DockController`].

use std::time::Instant;

use glam::Vec2;
use glyph_port::MouseButton;
use glyph_ui::{DockListScrollBounds, DockSide, DockTab, UiDrawList};
use glyph_wm::{OutputId, Rect2D};
use winit::window::CursorIcon;

use crate::input::VerticalWheel;

use super::actions::{
    context_menu_target, is_on_dock_resize_edge, parse_dock_hit_action, DockAction,
};
use super::config::{
    max_dock_width_for_viewport, DOCK_MAX_WIDTH, DOCK_MIN_WIDTH, DOCK_MOVE_DEADZONE_PX,
};
use super::controller::{DockController, DockDragState, DockPointerOutcome};

/// Screen-space pointer coordinates projected into a dock layer rect for hit-testing.
struct DockHitSurface<'a> {
    rect: Rect2D,
    screen_px: Vec2,
    local_px: Vec2,
    draw_list: Option<&'a UiDrawList>,
}

impl<'a> DockHitSurface<'a> {
    fn from_screen(
        dock_rect: Option<Rect2D>,
        draw_list: Option<&'a UiDrawList>,
        screen_px: Vec2,
    ) -> Option<Self> {
        let rect = dock_rect?;
        if !rect.contains(screen_px) {
            return None;
        }
        Some(Self {
            rect,
            screen_px,
            local_px: Vec2::new(screen_px.x - rect.x, screen_px.y - rect.y),
            draw_list,
        })
    }

    fn top_hit(&self) -> Option<&'a str> {
        self.draw_list
            .and_then(|dl| dl.hit_test(self.local_px.x, self.local_px.y))
    }

    fn hits_region(&self, region_id: &str) -> bool {
        self.draw_list.is_some_and(|dl| {
            let lx = self.local_px.x;
            let ly = self.local_px.y;
            dl.hit_boxes.iter().any(|hb| {
                hb.id == region_id
                    && lx >= hb.rect[0]
                    && lx <= hb.rect[0] + hb.rect[2]
                    && ly >= hb.rect[1]
                    && ly <= hb.rect[1] + hb.rect[3]
            })
        })
    }

    fn on_resize_edge(&self, side: DockSide) -> bool {
        is_on_dock_resize_edge(side, self.rect, self.screen_px)
    }
}

/// The topmost dock hit id at `screen_px`, when it is over the dock's `dock_rect`.
#[must_use]
pub fn dock_hit_at(
    dock_rect: Option<Rect2D>,
    dock_draw_list: Option<&UiDrawList>,
    screen_px: Vec2,
) -> Option<&str> {
    DockHitSurface::from_screen(dock_rect, dock_draw_list, screen_px)?.top_hit()
}

impl DockController {
    /// Cursor icon hint when hovering `screen_px` over `dock_rect` (or during an active dock drag).
    /// Returns `None` when idle and outside `dock_rect`.
    #[must_use]
    pub fn hover_cursor(
        &self,
        dock_rect: Option<Rect2D>,
        dock_draw_list: Option<&UiDrawList>,
        screen_px: Vec2,
    ) -> Option<CursorIcon> {
        match self.drag {
            DockDragState::Resize { .. } => return Some(CursorIcon::EwResize),
            DockDragState::MoveSide { .. } => return Some(CursorIcon::Grabbing),
            DockDragState::PendingMove { .. } => return Some(CursorIcon::Grab),
            DockDragState::ButtonCapture { .. } => return Some(CursorIcon::Default),
            DockDragState::Idle => {}
        }
        let surface = DockHitSurface::from_screen(dock_rect, dock_draw_list, screen_px)?;
        if !self.config.collapsed && surface.on_resize_edge(self.config.side) {
            return Some(CursorIcon::EwResize);
        }
        match surface.top_hit() {
            Some("dock:resize_edge") if !self.config.collapsed => {
                return Some(CursorIcon::EwResize);
            }
            Some("dock:drag_move") => return Some(CursorIcon::Grab),
            Some(id)
                if id != "dock:surface_list"
                    && id != "dock:hidden_list"
                    && id != "dock:app_list" =>
            {
                return Some(CursorIcon::Pointer);
            }
            _ => {}
        }
        Some(CursorIcon::Default)
    }

    /// Handle a mouse button press at `screen_px`.
    pub fn on_mouse_press(
        &mut self,
        output_id: OutputId,
        screen_px: Vec2,
        viewport: (f32, f32),
        dock_rect: Option<Rect2D>,
        dock_draw_list: Option<&UiDrawList>,
        button: MouseButton,
    ) -> DockPointerOutcome {
        if self.is_pointer_active() {
            let captured_btn = match self.drag {
                DockDragState::ButtonCapture { button: b, .. } => b,
                _ => MouseButton::Left,
            };
            return DockPointerOutcome {
                consumed: button == captured_btn,
                cursor: self.hover_cursor(dock_rect, dock_draw_list, screen_px),
                ..DockPointerOutcome::default()
            };
        }
        let Some(surface) = DockHitSurface::from_screen(dock_rect, dock_draw_list, screen_px)
        else {
            return DockPointerOutcome::default();
        };
        let hit_id = surface.top_hit();

        // Any click inside the dock surface is captured so neither press nor release leaks below.
        if button != MouseButton::Left {
            self.drag = DockDragState::ButtonCapture {
                output: output_id,
                button,
            };
            let menu = (button == MouseButton::Right)
                .then(|| hit_id.and_then(context_menu_target))
                .flatten();
            return DockPointerOutcome {
                consumed: true,
                actions: menu.map(DockAction::ContextMenu).into_iter().collect(),
                ..DockPointerOutcome::default()
            };
        }

        if !self.config.collapsed
            && (surface.on_resize_edge(self.config.side) || hit_id == Some("dock:resize_edge"))
        {
            let max_w =
                max_dock_width_for_viewport(viewport.0).clamp(DOCK_MIN_WIDTH, DOCK_MAX_WIDTH);
            let start_width = self.config.width.clamp(DOCK_MIN_WIDTH, max_w);
            self.drag = DockDragState::Resize {
                output: output_id,
                side: self.config.side,
                start_x: screen_px.x,
                start_width,
                original_width: self.config.width,
            };
            return DockPointerOutcome {
                consumed: true,
                actions: Vec::new(),
                cursor: Some(CursorIcon::EwResize),
                config_mutated: false,
                config_committed: false,
                redraw: true,
            };
        }

        if hit_id == Some("dock:drag_move") && !self.config.collapsed {
            self.drag = DockDragState::PendingMove {
                output: output_id,
                start_pt: screen_px,
                original_side: self.config.side,
            };
            return DockPointerOutcome {
                consumed: true,
                actions: Vec::new(),
                cursor: Some(CursorIcon::Grab),
                config_mutated: false,
                config_committed: false,
                redraw: false,
            };
        }

        self.drag = DockDragState::ButtonCapture {
            output: output_id,
            button: MouseButton::Left,
        };
        let mut actions = Vec::new();
        let mut config_mutated = false;
        let mut config_committed = false;

        if let Some(action) = hit_id.and_then(parse_dock_hit_action) {
            let mutated = self.apply_click_action(&action);
            config_mutated = mutated;
            config_committed = mutated;
            actions.push(action);
        }

        DockPointerOutcome {
            consumed: true,
            actions,
            cursor: Some(CursorIcon::Default),
            config_mutated,
            config_committed,
            redraw: true,
        }
    }

    fn apply_click_action(&mut self, action: &DockAction) -> bool {
        match action {
            DockAction::ToggleCollapse => {
                self.toggle_collapsed();
                true
            }
            DockAction::FlipSide => {
                self.config.side = self.config.side.flipped();
                if self.config.collapsed || self.anim.is_drawer_animating() {
                    let _ = self.anim.snap_drawer(self.config.collapsed);
                }
                true
            }
            DockAction::ToggleMinimap => {
                self.config.minimap_visible = !self.config.minimap_visible;
                true
            }
            DockAction::ToggleHiddenTerminals => {
                self.config.show_hidden_terminals = !self.config.show_hidden_terminals;
                true
            }
            DockAction::CycleGroupSort => {
                self.config.group_sort = self.config.group_sort.next();
                let _ = self.anim.snap_lists();
                true
            }
            DockAction::CycleRowStyle => {
                self.set_row_style(self.config.row_style.next());
                true
            }
            DockAction::ToggleMachine(host) => {
                self.toggle_machine_collapsed(host);
                false
            }
            DockAction::SetTab(tab) => {
                self.set_active_tab(*tab);
                false
            }
            _ => false,
        }
    }

    /// Handle cursor motion while a dock interaction may be active.
    pub fn on_mouse_move(
        &mut self,
        output_id: OutputId,
        screen_px: Vec2,
        viewport: (f32, f32),
    ) -> DockPointerOutcome {
        match self.drag {
            DockDragState::Idle => DockPointerOutcome::default(),
            DockDragState::ButtonCapture { output, .. } if output == output_id => {
                DockPointerOutcome {
                    consumed: true,
                    cursor: Some(CursorIcon::Default),
                    ..DockPointerOutcome::default()
                }
            }
            DockDragState::Resize {
                output,
                side,
                start_x,
                start_width,
                ..
            } if output == output_id => {
                let dx = screen_px.x - start_x;
                let raw = match side {
                    DockSide::Left => start_width + dx,
                    DockSide::Right => start_width - dx,
                };
                // Keep stored `DockConfig::width` strictly within `[DOCK_MIN_WIDTH, DOCK_MAX_WIDTH]`
                // even on sub-225px viewports (`effective_dock_width` handles visual clamping).
                let max_w =
                    max_dock_width_for_viewport(viewport.0).clamp(DOCK_MIN_WIDTH, DOCK_MAX_WIDTH);
                let next_w = raw.clamp(DOCK_MIN_WIDTH, max_w).round();
                let mut actions = Vec::new();
                let mut config_mutated = false;
                if (next_w - self.config.width).abs() > 0.25 {
                    self.config.width = next_w;
                    config_mutated = true;
                    actions.push(DockAction::SetWidth(next_w));
                }
                DockPointerOutcome {
                    consumed: true,
                    actions,
                    cursor: Some(CursorIcon::EwResize),
                    config_mutated,
                    config_committed: false,
                    redraw: true,
                }
            }
            DockDragState::PendingMove {
                output,
                start_pt,
                original_side,
            } if output == output_id => {
                if (screen_px - start_pt).length() < DOCK_MOVE_DEADZONE_PX {
                    return DockPointerOutcome {
                        consumed: true,
                        cursor: Some(CursorIcon::Grab),
                        ..DockPointerOutcome::default()
                    };
                }
                self.drag = DockDragState::MoveSide {
                    output,
                    original_side,
                };
                self.apply_move_side(screen_px, viewport)
            }
            DockDragState::MoveSide { output, .. } if output == output_id => {
                self.apply_move_side(screen_px, viewport)
            }
            _ => DockPointerOutcome {
                consumed: true,
                ..DockPointerOutcome::default()
            },
        }
    }

    fn apply_move_side(&mut self, screen_px: Vec2, viewport: (f32, f32)) -> DockPointerOutcome {
        let mid_x = viewport.0 * 0.5;
        let target_side = if screen_px.x < mid_x {
            DockSide::Left
        } else {
            DockSide::Right
        };
        let mut actions = Vec::new();
        let mut config_mutated = false;
        if target_side != self.config.side {
            self.config.side = target_side;
            config_mutated = true;
            actions.push(DockAction::SetSide(target_side));
        }
        DockPointerOutcome {
            consumed: true,
            actions,
            cursor: Some(CursorIcon::Grabbing),
            config_mutated,
            config_committed: false,
            redraw: true,
        }
    }

    /// Handle mouse button release.
    pub fn on_mouse_release(&mut self, button: MouseButton) -> DockPointerOutcome {
        if !self.is_pointer_active() {
            return DockPointerOutcome::default();
        }
        let expected_button = match self.drag {
            DockDragState::ButtonCapture { button: b, .. } => b,
            _ => MouseButton::Left,
        };
        if button != expected_button {
            return DockPointerOutcome::default();
        }
        let was_drag = self.is_dragging();
        let (_, config_committed) = self.finish_drag();
        DockPointerOutcome {
            consumed: true,
            actions: Vec::new(),
            cursor: Some(CursorIcon::Default),
            config_mutated: false,
            config_committed,
            redraw: was_drag,
        }
    }

    /// Hit-aware mouse wheel handler over the dock sidebar: scrolls `Apps` when the `Apps` tab is
    /// active (or over `dock:app_list`), `GROUPS` when over `dock:hidden_list`, otherwise
    /// `OTHER WINDOWS`. Consumes all scroll events inside `dock_rect` so they never leak below;
    /// returns `(consumed, moved)`.
    pub fn on_mouse_wheel_in_dock(
        &mut self,
        screen_px: Vec2,
        dock_rect: Option<Rect2D>,
        dock_draw_list: Option<&UiDrawList>,
        wheel: VerticalWheel,
        now: Instant,
        bounds: DockListScrollBounds,
    ) -> (bool, bool) {
        let Some(surface) = DockHitSurface::from_screen(dock_rect, dock_draw_list, screen_px)
        else {
            return (false, false);
        };
        let over_apps = self.active_tab == DockTab::Apps || surface.hits_region("dock:app_list");
        let over_hidden = !over_apps && surface.hits_region("dock:hidden_list");

        let moved = if over_apps {
            self.sync_app_bounds(bounds.live_apps);
            !self.config.collapsed && wheel.apply(&mut self.scroll.app, now)
        } else if over_hidden {
            self.sync_hidden_bounds(bounds.hidden_terminals);
            !self.config.collapsed && wheel.apply(&mut self.scroll.hidden, now)
        } else {
            self.sync_surface_bounds(bounds.open_surfaces);
            !self.config.collapsed && wheel.apply(&mut self.scroll.surface, now)
        };
        (true, moved)
    }
}
