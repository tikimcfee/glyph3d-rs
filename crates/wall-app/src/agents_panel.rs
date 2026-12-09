//! The egui bridge (`egui-ui`) between [`WallAgents`] and the Agent View panel: the panel's
//! input, drawing it, and applying its outputs. The panel's retained state
//! ([`AgentViewPanelState`]) belongs to the host (`App`), which passes it in.

use wall_agents::WallAgents;
use wall_core::wall::Wall;

use wall_ui::panels::agent_view::{AgentViewPanelInput, AgentViewPanelState};

/// The Agent View panel's side of [`WallAgents`], kept in the wall's host because
/// `crates/wall-agents` depends on no egui.
pub trait WallAgentsPanel {
    /// Build [`AgentViewPanelInput`] for the current frame in egui logical points
    /// (`PlacementUnits::Points`) from `wall`, the physical framebuffer `viewport_px`, and window
    /// `scale_factor`.
    fn panel_input(
        &self,
        wall: &Wall,
        viewport_px: (u32, u32),
        scale_factor: f64,
    ) -> AgentViewPanelInput;

    /// Build [`AgentViewPanelInput`] and render all visible Agent View cards into `ctx` using
    /// `panel_state`, appending any emitted verb lines to `out_verbs`.
    fn show_panel(
        &self,
        ctx: &egui::Context,
        panel_state: &mut AgentViewPanelState,
        wall: &Wall,
        viewport_px: (u32, u32),
        scale_factor: f64,
        out_verbs: &mut Vec<String>,
    );

    /// Apply side outputs from `panel_state` (`take_clicked_focus_id` -> `terminal.focus <id>`,
    /// `take_stick_bottom_changes` -> [`WallAgents::apply_stick_bottom_changes`]) and execute
    /// emitted `verbs`, returning `true` if `wall` or `AgentViews` state changed.
    fn apply_panel_outputs(
        &mut self,
        wall: &mut Wall,
        panel_state: &mut AgentViewPanelState,
        verbs: &[String],
    ) -> bool;
}

impl WallAgentsPanel for WallAgents {
    fn panel_input(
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
        let host = self.views_host(wall);
        AgentViewPanelInput::from_views(&host, self.views(), &camera, &shown_order)
    }

    fn show_panel(
        &self,
        ctx: &egui::Context,
        panel_state: &mut AgentViewPanelState,
        wall: &Wall,
        viewport_px: (u32, u32),
        scale_factor: f64,
        out_verbs: &mut Vec<String>,
    ) {
        let input = self.panel_input(wall, viewport_px, scale_factor);
        wall_ui::panels::agent_view::show(ctx, panel_state, &input, out_verbs);
    }

    fn apply_panel_outputs(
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
        if self.apply_stick_bottom_changes(wall, stick_changes) {
            changed = true;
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

#[cfg(test)]
mod tests {
    use std::sync::{Arc, Condvar, Mutex};
    use std::time::Instant;

    use agent_wire::{TranscriptResponse, TranscriptSession, TranscriptStreamFrame};
    use wall_agents::fake_bus::{FakeBus, CEILING};
    use wall_agents::{HostFilter, LiveTerminalMeta, WallAgentsOptions};
    use wall_core::wall::{TerminalAppeared, WallOptions as RulesOptions};

    use super::*;

    /// Wake-ups of the wall and changes of the fake bus, to wait on without sleeping.
    #[derive(Default)]
    struct Wakes {
        n: Mutex<u64>,
        cvar: Condvar,
    }

    impl Wakes {
        fn callback(self: &Arc<Self>) -> Arc<dyn Fn() + Send + Sync> {
            let me = Arc::clone(self);
            Arc::new(move || {
                *me.n.lock().unwrap() += 1;
                me.cvar.notify_all();
            })
        }
    }

    fn pump_until(
        agents: &mut WallAgents,
        wall: &mut Wall,
        wakes: &Wakes,
        what: &str,
        mut pred: impl FnMut(&WallAgents, &mut Wall) -> bool,
    ) {
        let deadline = Instant::now() + CEILING;
        loop {
            let seen = *wakes.n.lock().unwrap();
            let now = wall.now_ms();
            let _ = agents.pump(wall, now);
            if pred(agents, &mut *wall) {
                return;
            }
            assert!(Instant::now() < deadline, "timed out waiting for {what}");
            let mut n = wakes.n.lock().unwrap();
            while *n <= seen {
                let left = deadline.saturating_duration_since(Instant::now());
                if left.is_zero() {
                    break;
                }
                n = wakes.cvar.wait_timeout(n, left).unwrap().0;
            }
        }
    }

    /// The panel bridge over a fake bus: an open, following `gx-coder` view with `stick_bottom`
    /// unpinned and one unread live row, beside a `t2` shell; then `panel_input`, a clicked card
    /// focusing its terminal without moving the camera, and a stick-bottom change that syncs and
    /// clears the unread count.
    #[test]
    fn agents_panel_bridge_focuses_and_syncs_stick_bottom() {
        let bus = FakeBus::start("mac-dev");
        let view: agent_manager_core::View = serde_json::from_value(serde_json::json!({
            "at": "2026-11-26T18:00:00Z",
            "host": "mac-dev",
            "hosts": [{
                "host": "mac-dev",
                "reachable": true,
                "agents": [{
                    "name": "coder", "backend": "claude", "model": "claude-opus-4-6",
                    "session": "coder", "namespace": "agents", "cwd": "/home/user/work",
                    "created_at": "2026-11-26T17:55:00Z", "live": true, "attached": true,
                    "status": "processing", "session_id": "sess-coder-1", "harness": "claude"
                }],
                "sessions": [{
                    "session_id": "sess-coder-1", "harness": "claude", "size": 1200,
                    "mtime": "2026-11-26T18:00:00Z", "cwd": "/home/user/work",
                    "title": "Build native WallAgents", "status": "processing", "agent": "coder"
                }]
            }]
        }))
        .unwrap();
        bus.set_view(view);
        bus.set_transcript(
            "sess-coder-1",
            Ok(TranscriptResponse {
                agent: "coder".into(),
                session: TranscriptSession {
                    session_id: "sess-coder-1".into(),
                    harness: "claude".into(),
                    ..TranscriptSession::default()
                },
                events: vec![serde_json::json!({"op":"add","id":"ev-1","seq":3,"at":700,
                    "line":8,"ts":"2026-11-26T18:00:02Z","turn":{"id":"t1","index":1},
                    "kind":"prompt","prompt":{"origin":"human","text":"Wire WallAgents"}})],
                size: 1200,
                scrubbed: true,
                ..TranscriptResponse::default()
            }),
        );
        let wakes = Arc::new(Wakes::default());
        bus.observe(wakes.callback());

        let mut wall = Wall::in_memory(RulesOptions::default());
        wall.terminal_appeared(TerminalAppeared::new("gx-coder", 100, 30).with_title("claude"));
        wall.terminal_appeared(TerminalAppeared::new("t2", 80, 24).with_title("zsh"));
        let _ = wall.drain_effects();
        let mut agents = WallAgents::with_options(
            WallAgentsOptions {
                control_socket: Some(bus.control_path()),
                host_filter: HostFilter::All,
                ..WallAgentsOptions::default()
            },
            wakes.callback(),
        );

        pump_until(&mut agents, &mut wall, &wakes, "the fleet", |_, w| {
            w.run("wall.bus").text.contains("coder")
        });
        let open = agents.run_verb(&mut wall, "wall.agent gx-coder open");
        assert!(open.text.contains("open"), "{}", open.text);
        pump_until(
            &mut agents,
            &mut wall,
            &wakes,
            "the following view",
            |a, w| {
                let host = a.views_host(w);
                a.views()
                    .describe(&host, "gx-coder")
                    .is_some_and(|d| d.following && d.rows.len() == 1)
            },
        );
        bus.wait_stream("sess-coder-1");
        agents.set_live_terminal_meta(
            "gx-coder",
            LiveTerminalMeta {
                scrollback_rows: 120,
                view: 0,
                cursor_row: 14,
                alt_screen: false,
                pwd: "/home/user/work".to_string(),
                title: "claude".to_string(),
            },
        );
        agents.set_stick_bottom(&wall, "gx-coder", false).unwrap();
        bus.stream_send(
            "sess-coder-1",
            &TranscriptStreamFrame::Event(
                serde_json::json!({"op":"add","id":"ev-live","seq":5,"at":950,"line":12,
                    "ts":"2026-11-26T18:00:05Z","turn":{"id":"t1","index":1},"kind":"say",
                    "say":{"text":"WallAgents is live!","final":true}})
                .as_object()
                .cloned()
                .unwrap(),
            ),
        );
        pump_until(
            &mut agents,
            &mut wall,
            &wakes,
            "the unread live row",
            |a, w| {
                let host = a.views_host(w);
                a.views()
                    .describe(&host, "gx-coder")
                    .is_some_and(|d| d.rows.len() == 2 && d.unread_count == 1)
            },
        );

        // `panel_input` and `apply_panel_outputs` (`take_clicked_focus_id` +
        // `take_stick_bottom_changes`).
        wall.set_viewport(800.0, 500.0, 2.0);
        let _ = wall.run("wall.fit");
        for step in 1..=30 {
            let _ = wall.tick(0.05, f64::from(step) * 50.0);
        }
        let _ = wall.run("terminal.focus t2");
        assert_eq!(wall.focused_id(), Some("t2"));
        let pose_before = wall.camera().pose();

        let input = agents.panel_input(&wall, (1600, 1000), 2.0);
        assert_eq!(input.cards.len(), 1);
        assert_eq!(input.cards[0].view.id, "gx-coder");
        assert!(input.cards[0].terminal_screen_rect.is_some());

        let mut panel_state = AgentViewPanelState::new();
        panel_state.clicked_focus_id = Some("gx-coder".to_string());
        panel_state
            .stick_bottom_changes
            .push(("gx-coder".to_string(), true));
        assert!(agents.apply_panel_outputs(&mut wall, &mut panel_state, &[]));
        assert_eq!(
            wall.focused_id(),
            Some("gx-coder"),
            "a clicked card focuses its terminal"
        );
        assert_eq!(
            wall.camera().pose(),
            pose_before,
            "clicking a card focuses its terminal without moving the camera"
        );
        let after = agents.panel_input(&wall, (1600, 1000), 2.0);
        assert_eq!(
            after.cards[0].view.unread_count, 0,
            "pinning stick_bottom back clears the unread count"
        );
    }
}
