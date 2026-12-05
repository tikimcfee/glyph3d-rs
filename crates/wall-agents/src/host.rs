//! [`WallHostAdapter`]: the wall as `AgentViews`' host, and the two entry points a UI host's
//! Agent View panel goes through: [`WallAgents::views_host`] and
//! [`WallAgents::apply_stick_bottom_changes`].

use std::collections::HashMap;

use agent_feed::FleetSnapshot;
use wall_core::agent_view::AgentViewDims;
use wall_core::agent_views::{
    AgentTerminalSnapshot, AgentViewsConfig, AgentViewsHost, BusAgentHint,
};
use wall_core::layout::BAR_ROOM;
use wall_core::snap::GridSpec;
use wall_core::wall::Wall;

use super::options::LiveTerminalMeta;
use super::WallAgents;

/// Borrowed [`AgentViewsHost`] adapter over `Wall`, the latest [`FleetSnapshot`], and optional
/// live [`term_session::Sessions`] metadata.
pub(super) struct WallHostAdapter<'a> {
    pub(super) wall: &'a Wall,
    pub(super) fleet: Option<&'a FleetSnapshot>,
    pub(super) live_meta: &'a HashMap<String, LiveTerminalMeta>,
}

impl AgentViewsHost for WallHostAdapter<'_> {
    fn agent_views_config(&self) -> AgentViewsConfig {
        let cfg = self.wall.config();
        AgentViewsConfig {
            default_side: cfg.agent_view_side,
            dims: AgentViewDims::new(
                cfg.agent_view_width,
                cfg.agent_view_height,
                cfg.agent_view_gap,
            ),
            group_gap: cfg.group_gap,
            snap: cfg.snap,
            grid: GridSpec::new(
                cfg.grid_minor,
                cfg.grid_major_every.max(1.0) as u32,
                cfg.grid_min_px,
            ),
        }
    }

    fn terminal(&self, id: &str) -> Option<AgentTerminalSnapshot> {
        let entry = self.wall.terminal(id)?;
        let body_rect = self.wall.terminal_rect(id)?;
        let live = self.live_meta.get(id);
        let status_term = self.wall.termd().terminal(id);
        let scrolled_rows = live
            .map_or(0, |m| m.scrollback_rows)
            .max(status_term.map_or(0, |t| t.scrollback_rows));
        let cursor_row = live.map_or(0, |m| m.cursor_row);
        let alt_screen = entry.modes.alt_screen
            || live.is_some_and(|m| m.alt_screen)
            || status_term.is_some_and(|t| t.alt);
        let window_title = if !entry.shell_title.is_empty() {
            entry.shell_title.clone()
        } else if let Some(t) = live.map(|m| m.title.as_str()).filter(|s| !s.is_empty()) {
            t.to_string()
        } else {
            status_term.map_or_else(String::new, |t| t.title.clone())
        };
        let on_canvas = !self.wall.store().hidden(id);
        Some(AgentTerminalSnapshot {
            body_rect,
            position: entry.position,
            scrolled_rows,
            cursor_row,
            alt_screen,
            window_title,
            on_canvas,
        })
    }

    fn bar_height(&self, id: &str, zoom: f64) -> f64 {
        let Some(entry) = self.wall.terminal(id) else {
            return BAR_ROOM;
        };
        if let Some(override_room) = entry.bar_room_override {
            return override_room.max(0.0);
        }
        if (zoom - self.wall.camera().zoom()).abs() < 1e-6 {
            if let (Some(body), Some(win)) =
                (self.wall.terminal_rect(id), self.wall.window_rect(id))
            {
                return (win.max_y - body.max_y).max(0.0);
            }
        }
        BAR_ROOM
    }

    fn terminal_name(&self, id: &str) -> String {
        self.wall.name_of(id)
    }

    fn store_name(&self, id: &str) -> Option<String> {
        self.wall.store().name(id).map(str::to_owned)
    }

    fn attached_target(&self, id: &str) -> Option<String> {
        self.wall.store().attached(id).map(str::to_owned)
    }

    fn bus_agent(&self, target: &str) -> Option<BusAgentHint> {
        let hit = self.fleet.and_then(|snap| snap.find(target))?;
        Some(BusAgentHint {
            session_id: hit.session_id.clone(),
            cwd: hit.cwd.clone(),
        })
    }

    fn focused_id(&self) -> Option<&str> {
        self.wall.focused_id()
    }

    fn fullscreen_active(&self) -> bool {
        self.wall.fullscreen().active()
    }

    fn zoom(&self) -> f64 {
        self.wall.camera().zoom()
    }
}

impl WallAgents {
    /// The wall as [`AgentViewsHost`] for this feed: `wall` with the latest fleet snapshot and the
    /// live per-terminal metadata, as a UI host needs it to build its Agent View panel input
    /// beside [`WallAgents::views`].
    pub fn views_host<'a>(&'a self, wall: &'a Wall) -> impl AgentViewsHost + 'a {
        WallHostAdapter {
            wall,
            fleet: self.last_fleet.as_ref(),
            live_meta: &self.live_meta,
        }
    }

    /// Sync the panel's `(terminal_id, at_bottom)` stick-bottom changes into the views and the
    /// wall: set each view's stick-bottom, run `wall.agent.follow <id> on|off` for every terminal
    /// the wall still has, and remember the synced state. Returns `true` if the views changed.
    pub fn apply_stick_bottom_changes(
        &mut self,
        wall: &mut Wall,
        stick_changes: Vec<(String, bool)>,
    ) -> bool {
        let mut changed = false;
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
        changed
    }
}
