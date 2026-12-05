//! Shared test helpers: scratch dirs, stub `agent` scripts, waits and test views.

use super::*;
use agent_feed::AgentCli;
use agent_feed::Slice;

static SEQ: AtomicU64 = AtomicU64::new(0);

pub(super) struct Scratch(pub(super) PathBuf);

impl Scratch {
    pub(super) fn new(label: &str) -> Self {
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

pub(super) fn write_stub(path: &Path, body: &str) {
    fs::write(path, body).unwrap();
}

/// How long a test waits for the stub `agent` CLI to be run and read. It returns as soon
/// as the answer is there, so the room costs nothing on a quiet machine. At three seconds
/// (until 2026-11-27) one of these failed under a load average of 8 to 11, with nothing
/// wrong but the wait: a subprocess start can take that long beside other builds. (The
/// same class agent-feed's own tests gave a minute for.)
pub(super) const STUB_WAIT: Duration = Duration::from_secs(60);

/// The calls a stub logged, one per line, whole lines only: a last line the stub is still
/// writing (no newline yet) is left out. A wait that counted it read `task\tupdate` for a
/// call whose line went on to its arguments (2026-12-05, under load).
pub(super) fn logged_calls(path: &Path) -> Vec<String> {
    let text = fs::read_to_string(path).unwrap_or_default();
    let whole = text.rfind('\n').map_or("", |end| &text[..end]);
    whole.lines().map(str::to_string).collect()
}

pub(super) fn wait_until(timeout: Duration, mut pred: impl FnMut() -> bool) -> bool {
    let deadline = Instant::now() + timeout;
    while Instant::now() < deadline {
        if pred() {
            return true;
        }
        thread::sleep(Duration::from_millis(10));
    }
    pred()
}

/// A stub `agent` serving `manage view --json` from `view` and `events --all-hosts --json
/// --all-kinds` (printing `connected`, writing its pid to `pid`, then sleeping); while `down`
/// exists both die at once with `the bus is down` on stderr.
pub(super) fn write_fleet_stub(stub: &Path, view: &Path, pid: &Path, down: &Path) {
    write_stub(
        stub,
        &format!(
            "#!/bin/sh\nwhile [ $# -gt 0 ]; do case \"$1\" in --backend-config) shift; shift ;; -q|--quiet) shift ;; --*) shift ;; *) break ;; esac; done\n\
             case \"${{1:-}}\" in\n\
             manage)\n\
               if [ -f '{down}' ]; then echo 'the bus is down' >&2; exit 1; fi\n\
               cat '{view}'\n\
               ;;\n\
             events)\n\
               if [ -f '{down}' ]; then echo 'the bus is down' >&2; exit 1; fi\n\
               echo $$ > '{pid}'\n\
               printf '{{\"kind\":\"connected\"}}\\n'\n\
               exec sleep 600 ;;\n\
             esac\n",
            down = down.display(),
            pid = pid.display(),
            view = view.display(),
        ),
    );
}

/// One local agent, `name`, with `status`, as an `agent manage view --json` payload.
pub(super) fn fleet_view_json(name: &str, status: &str) -> String {
    serde_json::json!({
        "at": "2026-11-27T10:00:00Z",
        "host": "laptop-2",
        "hosts": [{
            "host": "laptop-2",
            "reachable": true,
            "slices": ["agents"],
            "data": { "dir": "/s/main" },
            "agents": [{
                "name": name,
                "backend": "claude",
                "session": name,
                "namespace": "agents",
                "created_at": "2026-11-27T10:00:00Z",
                "live": true,
                "attached": true,
                "status": status
            }]
        }]
    })
    .to_string()
}

pub(super) fn fast_fleet_options(stub: &Path) -> WallAgentsOptions {
    WallAgentsOptions {
        cli: AgentCli::shell_script(stub),
        host_filter: HostFilter::All,
        initial_backoff: Duration::from_millis(40),
        max_backoff: Duration::from_millis(80),
        view_read_timeout: VIEW_READ_TIMEOUT,
        ..WallAgentsOptions::default()
    }
}

/// What the wall lists of the bus: `(target, status)` per live agent.
pub(super) fn bus_rows(wall: &Wall) -> Vec<(String, String)> {
    wall_core::bus::bus_hosts(wall.bus_snapshot())
        .into_iter()
        .flat_map(|h| h.agents)
        .map(|a| (a.target.clone(), a.agent.status.clone().unwrap_or_default()))
        .collect()
}

pub(super) fn pid_is_alive(pid: &str) -> bool {
    std::process::Command::new("kill")
        .args(["-0", pid])
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .status()
        .is_ok_and(|s| s.success())
}

pub(super) fn seed_test_view(
    agents: &WallAgents,
    view: View,
    healthy: bool,
    work_stale: bool,
    slices: &[Slice],
) {
    let mut state = agents.feed_state.lock().unwrap();
    state.view = Some(view);
    state.view_healthy = healthy;
    state.work_stale = work_stale;
    state.loaded_slices = slices.iter().copied().collect();
}

pub(super) fn rich_action_test_view() -> View {
    serde_json::from_value(serde_json::json!({
        "at": "2026-12-05T09:00:00Z",
        "host": "laptop-2",
        "tasks_host": "monolith1",
        "stage_display": true,
        "hosts": [
            {
                "host": "laptop-2",
                "local": true,
                "reachable": true,
                "agents": [
                    {
                        "name": "coder",
                        "backend": "claude",
                        "live": true,
                        "status": "waiting",
                        "tool": "Bash",
                        "session": "coder"
                    },
                    {
                        "name": "old-coder",
                        "backend": "claude",
                        "live": true,
                        "status": "ended",
                        "session_id": "sess-old"
                    }
                ],
                "sessions": [
                    {
                        "session_id": "sess-stopped",
                        "harness": "agy",
                        "state": "ended",
                        "untracked": false,
                        "mtime": "2026-12-05T08:00:00Z",
                        "size": 1024
                    },
                    {
                        "session_id": "sess-running",
                        "harness": "agy",
                        "state": "running",
                        "untracked": false,
                        "mtime": "2026-12-05T08:50:00Z",
                        "size": 2048
                    },
                    {
                        "session_id": "sess-untracked",
                        "harness": "agy",
                        "state": "ended",
                        "untracked": true,
                        "mtime": "2026-12-05T08:00:00Z",
                        "size": 512
                    }
                ],
                "friction": [
                    {
                        "id": 14,
                        "kind": "bug",
                        "status": "open",
                        "summary": "Reap read thread race",
                        "votes": 2,
                        "created_at": "2026-12-05T08:00:00Z"
                    }
                ]
            },
            {
                "host": "monolith1",
                "local": false,
                "reachable": true,
                "agents": [
                    {
                        "name": "remote-coder",
                        "backend": "claude",
                        "live": true,
                        "status": "waiting",
                        "tool": "Edit",
                        "session": "remote-coder"
                    },
                    {
                        "name": "remote-old",
                        "backend": "claude",
                        "live": true,
                        "status": "ended",
                        "resumable": true,
                        "session_id": "sess-rem-old"
                    }
                ]
            }
        ],
        "tasks": [
            {
                "id": "monolith1-t-open",
                "title": "Open task",
                "state": "open",
                "priority": 1,
                "source": "glyph3d-rs"
            },
            {
                "id": "monolith1-t8",
                "title": "Docked Fleet panel",
                "state": "in_progress",
                "priority": 1,
                "owner": "coder@laptop-2",
                "source": "glyph3d-rs"
            },
            {
                "id": "monolith1-t-blocked",
                "title": "Blocked by open decision",
                "state": "blocked",
                "prev_state": "in_progress",
                "priority": 1,
                "owner": "coder@laptop-2",
                "source": "glyph3d-rs"
            }
        ],
        "decisions": [
            {
                "id": "monolith1-d17",
                "item_id": "monolith1-t-blocked",
                "kind": "design",
                "blocking": true,
                "question": "Topbar badge stale rule?",
                "status": "open",
                "options": [
                    { "key": "A", "label": "Dim when stale" },
                    { "key": "B", "label": "Hide when stale" }
                ]
            },
            {
                "id": "monolith1-d10",
                "item_id": "monolith1-t8",
                "kind": "design",
                "blocking": false,
                "question": "Already answered?",
                "status": "answered"
            }
        ]
    }))
    .unwrap()
}
