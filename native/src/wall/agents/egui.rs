//! The egui bridge (`egui-ui`) between [`WallAgents`] and the Agent View panel: the panel's
//! input, drawing it, and applying its outputs. The panel's retained state
//! ([`AgentViewPanelState`]) belongs to the host (`App`), which passes it in.

use wall_agents::WallAgents;
use wall_core::wall::Wall;

use crate::wall::panels::agent_view::{AgentViewPanelInput, AgentViewPanelState};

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
        crate::wall::panels::agent_view::show(ctx, panel_state, &input, out_verbs);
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
    use std::fs;
    use std::path::{Path, PathBuf};
    use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
    use std::sync::Arc;
    use std::thread;
    use std::time::{Duration, Instant};

    use agent_feed::AgentCli;
    use wall_agents::{LiveTerminalMeta, WallAgentsOptions};
    use wall_core::wall::{TerminalAppeared, WallOptions as RulesOptions};

    use super::*;

    // The stub `agent` helpers of `crates/wall-agents`' tests (`tests/support.rs`), which this
    // crate cannot reach: a scratch dir, writing the stub, and waiting on it.
    static SEQ: AtomicU64 = AtomicU64::new(0);

    struct Scratch(PathBuf);

    impl Scratch {
        fn new(label: &str) -> Self {
            let n = SEQ.fetch_add(1, Ordering::Relaxed);
            let dir = std::env::temp_dir().join(format!(
                "wall-agents-test-{label}-{}-{n}",
                std::process::id()
            ));
            fs::create_dir_all(&dir).unwrap();
            Self(dir)
        }
    }

    impl Drop for Scratch {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    fn write_stub(path: &Path, body: &str) {
        fs::write(path, body).unwrap();
    }

    const STUB_WAIT: Duration = Duration::from_secs(60);

    fn wait_until(timeout: Duration, mut pred: impl FnMut() -> bool) -> bool {
        let deadline = Instant::now() + timeout;
        while Instant::now() < deadline {
            if pred() {
                return true;
            }
            thread::sleep(Duration::from_millis(10));
        }
        pred()
    }

    /// The panel bridge against a stub `agent`: the state
    /// `stub_agent_drives_bus_snapshot_open_view_live_follow_load_earlier_and_jump` (in
    /// `crates/wall-agents`) builds up to its live unread row (an open, following `gx-coder` view
    /// with `stick_bottom` unpinned and one unread row, beside a `t2` shell), then that test's
    /// egui block, moved here verbatim: `panel_input`, a clicked card focusing its terminal
    /// without moving the camera, and a stick-bottom change that syncs and clears the unread
    /// count.
    #[test]
    fn agents_panel_bridge_focuses_and_syncs_stick_bottom() {
        let scratch = Scratch::new("full");
        let stub = scratch.0.join("agent");
        let calls_file = scratch.0.join("calls.log");
        let transcript_file = scratch.0.join("coder-session.jsonl");
        let follow_extra = scratch.0.join("follow-extra.jsonl");
        let view_agents_only = scratch.0.join("view-agents.json");
        let view_with_sessions = scratch.0.join("view-all.json");
        let initial_page = scratch.0.join("page-tail.jsonl");
        let earlier_page = scratch.0.join("page-earlier.jsonl");

        // Ensure `transcript_file` has >= 1024 bytes on disk so `until = 700` in `load_earlier`
        // stays below `stat_size` without clamping.
        fs::write(&transcript_file, "\n".repeat(1200)).unwrap();
        fs::write(&follow_extra, "").unwrap();
        fs::write(&calls_file, "").unwrap();

        let agent_row = serde_json::json!({
            "name": "coder",
            "backend": "claude",
            "model": "claude-opus-4-6",
            "session": "coder",
            "namespace": "agents",
            "cwd": "/Users/user/work",
            "created_at": "2026-11-26T17:55:00Z",
            "live": true,
            "attached": true,
            "status": "processing",
            "session_id": "sess-coder-1",
            "transcript": transcript_file,
            "harness": "claude"
        });
        let session_row = serde_json::json!({
            "session_id": "sess-coder-1",
            "harness": "claude",
            "path": transcript_file,
            "size": 1200,
            "mtime": "2026-11-26T18:00:00Z",
            "cwd": "/Users/user/work",
            "project": "glyph3d-rs",
            "title": "Build native WallAgents",
            "status": "processing",
            "agent": "coder"
        });
        fs::write(
            &view_agents_only,
            serde_json::json!({
                "at": "2026-11-26T18:00:00Z",
                "host": "mac-dev",
                "hosts": [{
                    "host": "mac-dev",
                    "reachable": true,
                    "slices": ["agents"],
                    "data": { "dir": "/tmp/fake-store" },
                    "agents": [agent_row]
                }]
            })
            .to_string(),
        )
        .unwrap();
        fs::write(
            &view_with_sessions,
            serde_json::json!({
                "at": "2026-11-26T18:00:00Z",
                "host": "mac-dev",
                "hosts": [{
                    "host": "mac-dev",
                    "reachable": true,
                    "slices": ["agents", "sessions"],
                    "data": { "dir": "/tmp/fake-store" },
                    "agents": [agent_row],
                    "sessions": [session_row]
                }]
            })
            .to_string(),
        )
        .unwrap();

        // Initial tail window starts at `at: 500` (so `oldest_at = 500`, `has_earlier = true`),
        // includes an orphan `update` for `ev-0` (which preceded `at: 500`), and includes a
        // provisional Stop-hook `say` that must be pruned before `--follow` starts!
        let tail_lines = [
            serde_json::json!({
                "type": "session",
                "session_id": "sess-coder-1",
                "harness": "claude",
                "cwd": "/Users/user/work",
                "title": "Build native WallAgents",
                "status": "processing"
            })
            .to_string(),
            serde_json::json!({
                "type": "event",
                "op": "update",
                "id": "ev-0",
                "seq": 2,
                "at": 500,
                "line": 5,
                "ts": "2026-11-26T18:00:01Z",
                "turn": { "id": "t1", "index": 1 },
                "kind": "tool",
                "tool": {
                    "id": "c0",
                    "name": "Bash",
                    "action": "bash",
                    "detail": "cargo test",
                    "result": { "status": "ok", "output": "test result: ok. 17 passed" }
                }
            })
            .to_string(),
            serde_json::json!({
                "type": "event",
                "op": "add",
                "id": "ev-1",
                "seq": 3,
                "at": 700,
                "line": 8,
                "ts": "2026-11-26T18:00:02Z",
                "turn": { "id": "t1", "index": 1 },
                "kind": "prompt",
                "prompt": { "origin": "human", "text": "Wire WallAgents off the window thread" }
            })
            .to_string(),
            serde_json::json!({
                "type": "event",
                "op": "add",
                "id": "ev-prov",
                "seq": 4,
                "at": 900,
                "line": 10,
                "ts": "2026-11-26T18:00:03Z",
                "turn": { "id": "t1", "index": 1 },
                "kind": "say",
                "say": { "text": "provisional stop hook", "final": true, "provisional": true }
            })
            .to_string(),
        ];
        fs::write(&initial_page, format!("{}\n", tail_lines.join("\n"))).unwrap();

        let older_lines = [serde_json::json!({
            "type": "event",
            "op": "add",
            "id": "ev-0",
            "seq": 1,
            "at": 0,
            "line": 1,
            "ts": "2026-11-26T18:00:00Z",
            "turn": { "id": "t1", "index": 1 },
            "kind": "tool",
            "tool": {
                "call_id": "c0",
                "name": "Bash",
                "action": "bash",
                "status": "pending",
                "input": "cargo test",
                "summary": "$ cargo test"
            }
        })
        .to_string()];
        fs::write(&earlier_page, format!("{}\n", older_lines.join("\n"))).unwrap();

        // Stub `agent` shell script serving `manage view`, `events`, and `transcript`.
        write_stub(
                &stub,
                &format!(
                    "#!/bin/sh\n\
                     printf '%s\\n' \"$*\" >> '{calls}'\n\
                     while [ $# -gt 0 ]; do case \"$1\" in --backend-config) shift; shift ;; -q|--quiet) shift ;; --*) shift ;; *) break ;; esac; done\n\
                     sub=\"${{1:-}}\"\n\
                     [ $# -gt 0 ] && shift\n\
                     case \"$sub\" in\n\
                       manage)\n\
                         case \" $* \" in\n\
                           *\"sessions\"*) cat '{view_all}' ;;\n\
                           *) cat '{view_agents}' ;;\n\
                         esac\n\
                         ;;\n\
                       events)\n\
                         printf '{{\"kind\":\"connected\"}}\\n'\n\
                         exec sleep 600\n\
                         ;;\n\
                       transcript)\n\
                         mode=\"window\"\n\
                         until_val=\"\"\n\
                         while [ $# -gt 0 ]; do\n\
                           case \"$1\" in\n\
                             --follow) mode=\"follow\" ;;\n\
                             --until) shift; until_val=\"$1\" ;;\n\
                           esac\n\
                           shift\n\
                         done\n\
                         if [ \"$mode\" = \"follow\" ]; then\n\
                           exec tail -n +1 -f '{follow_extra}'\n\
                         elif [ \"$until_val\" = \"700\" ]; then\n\
                           cat '{earlier}'\n\
                         else\n\
                           cat '{initial}'\n\
                         fi\n\
                         ;;\n\
                       *)\n\
                         exit 1\n\
                         ;;\n\
                     esac\n",
                    calls = calls_file.display(),
                    view_all = view_with_sessions.display(),
                    view_agents = view_agents_only.display(),
                    earlier = earlier_page.display(),
                    initial = initial_page.display(),
                    follow_extra = follow_extra.display(),
                ),
            );

        let mut wall = Wall::in_memory(RulesOptions::default());
        wall.terminal_appeared(TerminalAppeared::new("gx-coder", 100, 30).with_title("claude"));
        wall.terminal_appeared(TerminalAppeared::new("t2", 80, 24).with_title("zsh"));
        let _ = wall.drain_effects();

        let wakes = Arc::new(AtomicUsize::new(0));
        let wakes_cb = Arc::clone(&wakes);
        let mut agents = WallAgents::with_options(
            WallAgentsOptions {
                cli: AgentCli::shell_script(&stub),
                initial_backoff: Duration::from_millis(50),
                max_backoff: Duration::from_millis(200),
                ..WallAgentsOptions::default()
            },
            Arc::new(move || {
                wakes_cb.fetch_add(1, Ordering::SeqCst);
            }),
        );

        // `gx-coder` is an agent terminal, so `pump` starts following `Slice::Agents` ONLY (not
        // `Slice::Sessions`) and delivers `Wall::set_bus_snapshot`.
        let _ = agents.pump(&mut wall, 0.0);
        assert!(
            wait_until(STUB_WAIT, || {
                let _ = agents.pump(&mut wall, 0.0);
                wall.run("wall.bus").text.contains("coder")
            }),
            "bus snapshot should populate wall.bus, got: {}",
            wall.run("wall.bus").text
        );
        let calls_before_view = fs::read_to_string(&calls_file).unwrap_or_default();
        assert!(
                !calls_before_view.contains("sessions"),
                "sessions slice must not be requested while no Agent View is open; calls:\n{calls_before_view}"
            );

        // Open Agent View on `gx-coder`: `pump` enables `Slice::Sessions`, pairs `sess-coder-1`,
        // reads the tail window, prunes the provisional reply, and starts `--follow`!
        let open_reply = agents.run_verb(&mut wall, "wall.agent gx-coder open");
        assert!(
            open_reply.text.contains("open"),
            "reply: {}",
            open_reply.text
        );

        assert!(
                wait_until(STUB_WAIT, || {
                    let _ = agents.pump(&mut wall, 0.0);
                    let host = agents.views_host(&wall);
                    agents
                        .views()
                        .describe(&host, "gx-coder")
                        .is_some_and(|d| d.following && d.rows.len() == 1)
                }),
                "Agent View should hydrate `ev-1`, prune `ev-prov`, hold `ev-0` in orphans, and enter following"
            );

        // Unpin `stick_bottom`, stamp live terminal scrollback metadata, and append a live `add` +
        // `update` to `follow_extra`.
        agents.set_live_terminal_meta(
            "gx-coder",
            LiveTerminalMeta {
                scrollback_rows: 120,
                view: 0,
                cursor_row: 14,
                alt_screen: false,
                pwd: "/Users/user/work".to_string(),
                title: "claude".to_string(),
            },
        );
        agents.set_stick_bottom(&wall, "gx-coder", false).unwrap();

        let live_events = format!(
            "{}\n{}\n",
            serde_json::json!({
                "type": "event",
                "op": "add",
                "id": "ev-live",
                "seq": 5,
                "at": 950,
                "line": 12,
                "ts": "2026-11-26T18:00:05Z",
                "turn": { "id": "t1", "index": 1 },
                "kind": "say",
                "say": { "text": "WallAgents is live!", "final": true }
            }),
            serde_json::json!({
                "type": "event",
                "op": "update",
                "id": "ev-live",
                "seq": 6,
                "at": 990,
                "line": 13,
                "ts": "2026-11-26T18:00:06Z",
                "turn": { "id": "t1", "index": 1 },
                "kind": "say",
                "say": { "text": "WallAgents is live and updated!", "final": true }
            }),
        );
        fs::write(&follow_extra, live_events).unwrap();

        assert!(
            wait_until(STUB_WAIT, || {
                let _ = agents.pump(&mut wall, 0.0);
                let host = agents.views_host(&wall);
                agents.views().describe(&host, "gx-coder").is_some_and(|d| {
                    d.rows.len() == 2
                        && d.unread_count == 1
                        && d.rows[1].summary.summary.contains("live and updated")
                })
            }),
            "live add + in-place update should fold into rows and increment unread_count"
        );

        // Test egui `panel_input` & `apply_panel_outputs` (`take_clicked_focus_id` +
        // `take_stick_bottom_changes`).
        {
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
            let changed = agents.apply_panel_outputs(&mut wall, &mut panel_state, &[]);
            assert!(changed);
            assert_eq!(
                wall.focused_id(),
                Some("gx-coder"),
                "take_clicked_focus_id must focus terminal without camera-framing"
            );
            assert_eq!(
                wall.camera().pose(),
                pose_before,
                "clicking card focuses terminal without moving the camera"
            );
            let after_input = agents.panel_input(&wall, (1600, 1000), 2.0);
            assert_eq!(
                after_input.cards[0].view.unread_count, 0,
                "pinning stick_bottom back to true must clear unread_count"
            );
        }

        agents.shutdown();
    }
}
