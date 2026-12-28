//! Host-side 2D spatial minimap model construction, hover resolution, and click-to-jump routing.

use glyph_ui::{MinimapModel, MinimapWindow, MinimapWorkspace};
use glyph_wm::{Output, OutputId, WindowId, WmAction, WmState, WorkspaceId};

use crate::app::StageApp;
use crate::input::parse_minimap_ws_hit_id;

impl StageApp {
    /// Build a [`MinimapModel`] for `out` preserving each workspace's 2D `(grid_row, grid_col)`
    /// coordinates, `layout_area` `(width, height)`, visible tiled and floating windows, and
    /// optional hovered workspace feedback.
    pub(in crate::app) fn build_minimap_model_for(
        &self,
        out: &Output,
        hovered_workspace: Option<WorkspaceId>,
    ) -> MinimapModel {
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
                        if !w.visible || (!w.flags.floating && w.z_stack_depth > 0) {
                            return;
                        }
                        let (x, y) = if w.flags.floating {
                            // Floating `local_rect` is output-local; project into the workspace's
                            // active viewport coordinates so floating visitors sit inside the
                            // viewport even when a dock reserves `la.x` or the strip is scrolled.
                            (
                                (w.local_rect.x - la.x) + ws.view_offset,
                                w.local_rect.y - la.y,
                            )
                        } else {
                            (w.local_rect.x, w.local_rect.y)
                        };
                        windows.push(MinimapWindow {
                            window_id: wid.0,
                            rect: [x, y, w.local_rect.width, w.local_rect.height],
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
            hovered_workspace: hovered_workspace.map(|ws_id| ws_id.0),
        }
    }

    /// Handle a left-click on a minimap hit box (`minimap:ws:<id>` or `minimap:win:<id>`).
    ///
    /// Returns `true` when the hit box matched a live workspace or window and dispatched navigation.
    pub(in crate::app) fn handle_minimap_hit_click(
        &mut self,
        output_id: OutputId,
        hit_id: &str,
    ) -> bool {
        if let Some(id) = parse_minimap_ws_hit_id(hit_id) {
            let ws_id = WorkspaceId(id);
            if !self.wm.workspaces.contains_key(&ws_id) {
                return false;
            }
            self.world_field.set_focused(false);
            if self.wm.seat.active_output != Some(output_id)
                && self.wm.outputs.contains_key(&output_id)
            {
                self.dispatch_wm_action(WmAction::FocusOutput(output_id));
            }
            self.dispatch_wm_action(WmAction::SwitchWorkspace(ws_id));
            self.drain_wm_effects();
            self.screens.mark_redraw_all();
            return true;
        }
        if let Some(rest) = hit_id.strip_prefix("minimap:win:") {
            let Ok(id) = rest.parse::<u64>() else {
                return false;
            };
            let win_id = WindowId(id);
            if !self.wm.windows.contains_key(&win_id) {
                return false;
            }
            self.world_field.set_focused(false);
            self.dispatch_wm_action(WmAction::FocusWindow(win_id));
            self.drain_wm_effects();
            self.screens.mark_redraw_all();
            return true;
        }
        false
    }

    /// Resolve which workspace is hovered from a minimap hit box id (`minimap:ws:<id>` or
    /// `minimap:win:<id>`), returning `None` for non-minimap or unknown ids.
    pub(in crate::app) fn parse_minimap_hovered_workspace(
        hit_id: Option<&str>,
        wm: &WmState,
    ) -> Option<WorkspaceId> {
        let hit_id = hit_id?;
        if let Some(id) = parse_minimap_ws_hit_id(hit_id) {
            let ws_id = WorkspaceId(id);
            return wm.workspaces.contains_key(&ws_id).then_some(ws_id);
        }
        if let Some(rest) = hit_id.strip_prefix("minimap:win:") {
            let win_id = WindowId(rest.parse::<u64>().ok()?);
            return wm
                .window_workspace
                .get(&win_id)
                .copied()
                .filter(|ws_id| wm.workspaces.contains_key(ws_id));
        }
        None
    }
}

#[cfg(test)]
mod tests {
    use glyph_wm::{SplitPlacement, WindowSpec};

    use super::*;
    use crate::app::control::tests::{private_dir, test_app};

    fn open_dummy(app: &mut StageApp, title: &str, placement: SplitPlacement) -> WindowId {
        let sid = app.alloc_surface_id();
        app.wm
            .open_window_split(WindowSpec::new(sid, title, "glyph.terminal"), placement)
            .expect("open dummy window")
    }

    #[test]
    fn build_minimap_model_preserves_2d_grid_layout_area_and_hovered_workspace() {
        let dir = private_dir("minimap-2d-grid");
        let mut app = test_app(&dir.0);
        let out_id = *app.wm.outputs.keys().next().expect("primary output");

        // Populate (0, 0) so the growing grid opens trailing (0, 1) and (1, 0).
        let w00 = open_dummy(&mut app, "cell-0-0", SplitPlacement::Default);
        let ws00 = app.wm.outputs[&out_id].workspace_grid[0][0];
        let ws01 = app.wm.outputs[&out_id].workspace_grid[0][1];
        let ws10 = app.wm.outputs[&out_id].workspace_grid[1][0];

        // Populate (0, 1) and (1, 0) to form a multi-row, multi-column 2D grid.
        app.wm.dispatch(WmAction::SwitchWorkspace(ws01));
        let w01 = open_dummy(&mut app, "cell-0-1", SplitPlacement::Default);
        app.wm.dispatch(WmAction::SwitchWorkspace(ws10));
        let w10 = open_dummy(&mut app, "cell-1-0", SplitPlacement::Default);

        let out = app.wm.outputs[&out_id].clone();
        let la = app.wm.layout_area(out_id);
        let model = app.build_minimap_model_for(&out, Some(ws01));

        assert_eq!(model.hovered_workspace, Some(ws01.0));
        assert!(
            model.workspaces.len() >= 4,
            "expected multi-row, multi-column growing grid, got {}",
            model.workspaces.len()
        );

        let find_ws = |id: WorkspaceId| {
            model
                .workspaces
                .iter()
                .find(|w| w.workspace_id == id.0)
                .expect("workspace present in minimap model")
        };

        let m00 = find_ws(ws00);
        assert_eq!((m00.grid_row, m00.grid_col), (0, 0));
        assert!(!m00.active);
        assert!((m00.view_width - la.width).abs() < 1e-3);
        assert!((m00.view_height - la.height).abs() < 1e-3);
        assert!(m00.windows.iter().any(|w| w.window_id == w00.0));

        let m01 = find_ws(ws01);
        assert_eq!((m01.grid_row, m01.grid_col), (0, 1));
        assert!(!m01.active);
        assert!(m01.windows.iter().any(|w| w.window_id == w01.0));

        let m10 = find_ws(ws10);
        assert_eq!((m10.grid_row, m10.grid_col), (1, 0));
        assert!(m10.active);
        assert!(m10.windows.iter().any(|w| w.window_id == w10.0));
    }

    #[test]
    fn build_minimap_model_filters_hidden_tabs_and_marks_floating_windows() {
        let dir = private_dir("minimap-tabs-float");
        let mut app = test_app(&dir.0);
        let out_id = *app.wm.outputs.keys().next().expect("primary output");

        // Stack two windows in one column and make the column tabbed so one tab is hidden.
        let tab_a = open_dummy(&mut app, "tab-a", SplitPlacement::Default);
        let tab_b = open_dummy(&mut app, "tab-b", SplitPlacement::Horizontal);
        app.wm.dispatch(WmAction::ToggleTabbed);

        // Open a third window and float it.
        let flt = open_dummy(&mut app, "floater", SplitPlacement::Default);
        app.wm.dispatch(WmAction::ToggleFloating);
        assert!(app.wm.windows[&flt].flags.floating);
        assert!(
            !app.wm.windows[&tab_a].visible || !app.wm.windows[&tab_b].visible,
            "one tab in the tabbed column must be hidden"
        );

        let out = app.wm.outputs[&out_id].clone();
        let model = app.build_minimap_model_for(&out, None);
        let ws = model
            .workspaces
            .iter()
            .find(|w| w.workspace_id == out.active_workspace.0)
            .expect("active workspace");

        // Hidden tab is filtered out; visible tab and floating window remain.
        let visible_tab = if app.wm.windows[&tab_a].visible {
            tab_a
        } else {
            tab_b
        };
        let hidden_tab = if visible_tab == tab_a { tab_b } else { tab_a };

        assert!(ws
            .windows
            .iter()
            .any(|w| w.window_id == visible_tab.0 && !w.floating));
        assert!(
            ws.windows.iter().all(|w| w.window_id != hidden_tab.0),
            "inactive hidden tab must be omitted from minimap"
        );
        let flt_entry = ws
            .windows
            .iter()
            .find(|w| w.window_id == flt.0)
            .expect("floating window present");
        assert!(flt_entry.floating);
    }

    #[test]
    fn handle_minimap_hit_click_jumps_to_workspace_and_focuses_window() {
        let dir = private_dir("minimap-click-jump");
        let mut app = test_app(&dir.0);
        let out_id = *app.wm.outputs.keys().next().expect("primary output");

        let w0 = open_dummy(&mut app, "win-0", SplitPlacement::Default);
        let ws0 = app.wm.outputs[&out_id].workspace_grid[0][0];
        let ws1 = app.wm.outputs[&out_id].workspace_grid[0][1];

        // Put a window on (0, 1), then return to (0, 0).
        app.wm.dispatch(WmAction::SwitchWorkspace(ws1));
        let w1 = open_dummy(&mut app, "win-1", SplitPlacement::Default);
        app.wm.dispatch(WmAction::SwitchWorkspace(ws0));
        assert_eq!(app.wm.outputs[&out_id].active_workspace, ws0);

        // Clicking `minimap:ws:<ws1>` switches workspace and focuses output.
        assert!(app.handle_minimap_hit_click(out_id, &format!("minimap:ws:{}", ws1.0)));
        assert_eq!(app.wm.outputs[&out_id].active_workspace, ws1);
        assert_eq!(app.wm.seat.active_output, Some(out_id));

        // Clicking `minimap:win:<w0>` jumps back to ws0 and focuses w0.
        assert!(app.handle_minimap_hit_click(out_id, &format!("minimap:win:{}", w0.0)));
        assert_eq!(app.wm.outputs[&out_id].active_workspace, ws0);
        assert_eq!(app.wm.seat.keyboard_focus, Some(w0));

        // Clicking `minimap:win:<w1>` focuses w1 on ws1.
        assert!(app.handle_minimap_hit_click(out_id, &format!("minimap:win:{}", w1.0)));
        assert_eq!(app.wm.outputs[&out_id].active_workspace, ws1);
        assert_eq!(app.wm.seat.keyboard_focus, Some(w1));

        // Unknown / malformed / non-minimap hits return false without disrupting focus.
        assert!(!app.handle_minimap_hit_click(out_id, "minimap:ws:999999"));
        assert!(!app.handle_minimap_hit_click(out_id, "minimap:win:999999"));
        assert!(!app.handle_minimap_hit_click(out_id, "minimap:ws:notanumber"));
        assert!(!app.handle_minimap_hit_click(out_id, "dock:toggle_minimap"));
        assert_eq!(app.wm.seat.keyboard_focus, Some(w1));
    }

    #[test]
    fn parse_minimap_hovered_workspace_resolves_ws_and_win_hits() {
        let dir = private_dir("minimap-hover-parse");
        let mut app = test_app(&dir.0);
        let out_id = *app.wm.outputs.keys().next().expect("primary output");

        let w0 = open_dummy(&mut app, "win-0", SplitPlacement::Default);
        let ws0 = app.wm.outputs[&out_id].workspace_grid[0][0];
        let ws1 = app.wm.outputs[&out_id].workspace_grid[0][1];
        app.wm.dispatch(WmAction::SwitchWorkspace(ws1));
        let w1 = open_dummy(&mut app, "win-1", SplitPlacement::Default);

        assert_eq!(
            StageApp::parse_minimap_hovered_workspace(
                Some(&format!("minimap:ws:{}", ws0.0)),
                &app.wm
            ),
            Some(ws0)
        );
        assert_eq!(
            StageApp::parse_minimap_hovered_workspace(
                Some(&format!("minimap:win:{}", w0.0)),
                &app.wm
            ),
            Some(ws0)
        );
        assert_eq!(
            StageApp::parse_minimap_hovered_workspace(
                Some(&format!("minimap:win:{}", w1.0)),
                &app.wm
            ),
            Some(ws1)
        );
        assert_eq!(
            StageApp::parse_minimap_hovered_workspace(Some("minimap:ws:999999"), &app.wm),
            None
        );
        assert_eq!(
            StageApp::parse_minimap_hovered_workspace(Some("minimap:win:999999"), &app.wm),
            None
        );
        assert_eq!(
            StageApp::parse_minimap_hovered_workspace(Some("dock:ws:1"), &app.wm),
            None
        );
        assert_eq!(
            StageApp::parse_minimap_hovered_workspace(None, &app.wm),
            None
        );
    }

    #[test]
    fn minimap_hover_invalidates_cached_draw_list_and_leave_hover_clears_it() {
        let dir = private_dir("minimap-hover-cache");
        let mut app = test_app(&dir.0);
        let out_id = *app.wm.outputs.keys().next().expect("primary output");
        app.install_output_hud_layers(out_id);
        let _ = open_dummy(&mut app, "win-0", SplitPlacement::Default);
        let ws1 = app.wm.outputs[&out_id].workspace_grid[0][1];

        // Build minimap twice at rest -> Arc cache hit (identical pointer).
        let built1 = app.build_hud_for_output(out_id, None);
        let minimap_lid = app.outputs[&out_id].hud.minimap;
        let dl1 = built1
            .iter()
            .find(|(lid, _, _)| *lid == minimap_lid)
            .map(|(_, _, dl)| std::sync::Arc::clone(dl))
            .expect("minimap built");
        let built2 = app.build_hud_for_output(out_id, None);
        let dl2 = built2
            .iter()
            .find(|(lid, _, _)| *lid == minimap_lid)
            .map(|(_, _, dl)| std::sync::Arc::clone(dl))
            .expect("minimap cached");
        assert!(std::sync::Arc::ptr_eq(&dl1, &dl2));

        // Setting `minimap_hovered_ws` must invalidate `cached_minimap` and rebuild.
        app.outputs.get_mut(&out_id).unwrap().minimap_hovered_ws = Some(ws1);
        let built3 = app.build_hud_for_output(out_id, None);
        let dl3 = built3
            .iter()
            .find(|(lid, _, _)| *lid == minimap_lid)
            .map(|(_, _, dl)| std::sync::Arc::clone(dl))
            .expect("minimap rebuilt on hover");
        assert!(
            !std::sync::Arc::ptr_eq(&dl1, &dl3),
            "hovering a minimap workspace must invalidate the cached draw list"
        );
        assert_eq!(
            app.outputs[&out_id]
                .cached_minimap
                .as_ref()
                .unwrap()
                .key
                .hovered_workspace,
            Some(ws1.0)
        );

        // `leave_hover` clears `minimap_hovered_ws` back to `None` and rebuilds clean.
        app.leave_hover();
        assert_eq!(app.outputs[&out_id].minimap_hovered_ws, None);
        let built4 = app.build_hud_for_output(out_id, None);
        let dl4 = built4
            .iter()
            .find(|(lid, _, _)| *lid == minimap_lid)
            .map(|(_, _, dl)| std::sync::Arc::clone(dl))
            .expect("minimap rebuilt on leave");
        assert!(!std::sync::Arc::ptr_eq(&dl3, &dl4));
    }
}
