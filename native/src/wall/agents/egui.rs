//! The egui bridge (`egui-ui`): the Agent View panel's input, drawing and outputs.

use wall_core::wall::Wall;

#[cfg(feature = "egui-ui")]
use crate::wall::panels::agent_view::{AgentViewPanelInput, AgentViewPanelState};

use super::host::WallHostAdapter;
use super::WallAgents;

impl WallAgents {
    /// Borrow the retained [`AgentViewPanelState`] owned by [`WallAgents`].
    #[cfg(feature = "egui-ui")]
    pub fn panel_state(&self) -> &AgentViewPanelState {
        &self.panel_state
    }

    /// Mutably borrow the retained [`AgentViewPanelState`] owned by [`WallAgents`].
    #[cfg(feature = "egui-ui")]
    pub fn panel_state_mut(&mut self) -> &mut AgentViewPanelState {
        &mut self.panel_state
    }

    /// Build [`AgentViewPanelInput`] for the current frame in egui logical points
    /// (`PlacementUnits::Points`) from `wall`, the physical framebuffer `viewport_px`, and window
    /// `scale_factor`.
    #[cfg(feature = "egui-ui")]
    pub fn panel_input(
        &self,
        wall: &Wall,
        viewport_px: (u32, u32),
        scale_factor: f64,
    ) -> AgentViewPanelInput {
        let sf = scale_factor.max(0.1);
        let vw = (f64::from(viewport_px.0) / sf).max(1.0);
        let vh = (f64::from(viewport_px.1) / sf).max(1.0);
        let camera = wall_core::camera::WallCamera::new(wall.camera().pose(), vw, vh);
        let shown_order = wall.model().shown_order();
        let host = WallHostAdapter {
            wall,
            fleet: self.last_fleet.as_ref(),
            live_meta: &self.live_meta,
        };
        AgentViewPanelInput::from_views(&host, &self.views, &camera, &shown_order)
    }

    /// Build [`AgentViewPanelInput`] and render all visible Agent View cards into `ctx` using
    /// `self.panel_state`, appending any emitted verb lines to `out_verbs`.
    #[cfg(feature = "egui-ui")]
    pub fn show_panel(
        &mut self,
        ctx: &egui::Context,
        wall: &Wall,
        viewport_px: (u32, u32),
        scale_factor: f64,
        out_verbs: &mut Vec<String>,
    ) {
        let input = self.panel_input(wall, viewport_px, scale_factor);
        crate::wall::panels::agent_view::show(ctx, &mut self.panel_state, &input, out_verbs);
    }

    /// Apply side outputs from `self.panel_state` (`take_clicked_focus_id`,
    /// `take_stick_bottom_changes`) and execute `verbs` after the egui pass completes.
    #[cfg(feature = "egui-ui")]
    pub fn apply_own_panel_outputs(&mut self, wall: &mut Wall, verbs: &[String]) -> bool {
        let mut state = std::mem::take(&mut self.panel_state);
        let changed = self.apply_panel_outputs(wall, &mut state, verbs);
        self.panel_state = state;
        changed
    }

    /// Apply side outputs from an explicit [`AgentViewPanelState`] (`take_clicked_focus_id` ->
    /// `terminal.focus <id>`, `take_stick_bottom_changes` -> [`AgentViews::set_stick_bottom`](wall_core::agent_views::AgentViews::set_stick_bottom))
    /// and execute emitted `verbs`, returning `true` if `wall` or `AgentViews` state changed.
    #[cfg(feature = "egui-ui")]
    pub fn apply_panel_outputs(
        &mut self,
        wall: &mut Wall,
        panel_state: &mut AgentViewPanelState,
        verbs: &[String],
    ) -> bool {
        let mut changed = false;

        if let Some(focus_id) = panel_state.take_clicked_focus_id() {
            if wall.terminal(&focus_id).is_some() && wall.focused_id() != Some(focus_id.as_str()) {
                let _ = wall.run(["terminal.focus", focus_id.as_str()]);
                changed = true;
            }
        }

        let stick_changes = panel_state.take_stick_bottom_changes();
        if !stick_changes.is_empty() {
            let gen_before = self.views.generation();
            {
                let host = WallHostAdapter {
                    wall,
                    fleet: self.last_fleet.as_ref(),
                    live_meta: &self.live_meta,
                };
                for (id, at_bottom) in &stick_changes {
                    let _ = self.views.set_stick_bottom(&host, id, *at_bottom);
                }
            }
            for (id, at_bottom) in stick_changes {
                if wall.terminal(&id).is_some() {
                    let mode = if at_bottom { "on" } else { "off" };
                    let _ = wall.run(["wall.agent.follow", id.as_str(), mode]);
                    self.synced_stick_bottom.insert(id, at_bottom);
                }
            }
            if self.views.generation() != gen_before {
                changed = true;
            }
        }

        for line in verbs {
            let trimmed = line.trim();
            if trimmed.is_empty() {
                continue;
            }
            let _ = self.run_verb(wall, trimmed);
            changed = true;
        }

        let now = wall.now_ms();
        if self.pump(wall, now) {
            changed = true;
        }
        changed
    }
}
