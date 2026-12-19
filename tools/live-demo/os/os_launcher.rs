//! On-Demand Resident Terminal & Agent Studio (`os_launcher`)
//!
//! Pure sandboxed Rust (zero `std::fs`, zero `std::process`), styled in Stage's calm,
//! borderless `ui-soft` aesthetic and toggled ON/OFF on demand from Stage's native
//! Sidebar `Apps` tab (0-frame teardown when paused; `Inst` preserved on resume).
//!
//! Inspects live `g3d-termd` groups/terminals and `fleet` agents (sorting live agents
//! ahead of ended ones) strictly through `Host<LiveCtx>` capability syscalls, spawns
//! and labels real terminals (`SpawnTerminal` + `SetTerminalLabel`), focuses terminals
//! (`FocusTerminal`), and emits 0-frame in-memory `SendMessage` IPC to `ipc_ledger`.

use glyph_live_api::{
    canvas_button, canvas_card, canvas_rect, canvas_text, canvas_text_clipped, event_kind,
    event_payload, event_sender, event_topic, fleet_agent_count, fleet_agent_info, fleet_connected,
    fleet_enabled, fleet_local_host, focus_terminal, local_terminal_group, notice, redraw, reply,
    send_message, set_terminal_label, spawn_agent, spawn_terminal, terminal_count,
    terminal_group_count, terminal_info, viewport, FleetAgentSummary, Host, LiveCtx, EVENT_COMMAND,
    EVENT_HIT, EVENT_IPC,
};

// Calm borderless `ui-soft` palette matching Stage's native sidebar.
const SURFACE_BG: [f32; 4] = [0.072, 0.084, 0.114, 0.94];
const SURFACE_EDGE: [f32; 4] = [0.22, 0.27, 0.36, 0.42];
const SURFACE_SOFT: [f32; 4] = [0.098, 0.114, 0.154, 0.90];
const SURFACE_ALT: [f32; 4] = [0.090, 0.106, 0.144, 0.72];
const SURFACE_FOC: [f32; 4] = [0.118, 0.168, 0.194, 0.92];
const HAIRLINE: [f32; 4] = [0.24, 0.29, 0.38, 0.36];
const NO_BORDER: [f32; 4] = [0.0; 4];

const EMERALD: [f32; 4] = [0.24, 0.86, 0.62, 1.0];
const CYAN: [f32; 4] = [0.36, 0.76, 0.96, 1.0];
const AMBER: [f32; 4] = [0.95, 0.74, 0.28, 1.0];
const VIOLET: [f32; 4] = [0.68, 0.58, 0.96, 1.0];
const TEXT_HI: [f32; 4] = [0.92, 0.94, 0.98, 1.0];
const TEXT_MID: [f32; 4] = [0.74, 0.80, 0.88, 1.0];
const TEXT_DIM: [f32; 4] = [0.54, 0.60, 0.70, 1.0];

pub struct StudioState {
    pub spawned_count: u32,
    pub ipc_sent: u32,
    pub ipc_rx: u32,
    pub last_status: String,
}

pub fn init() -> Box<StudioState> {
    Box::new(StudioState {
        spawned_count: 0,
        ipc_sent: 0,
        ipc_rx: 0,
        last_status: "on-demand capability studio ready".to_owned(),
    })
}

fn is_agent_ended(status: &str) -> bool {
    matches!(
        status.trim(),
        "ended" | "stopped" | "killed" | "exited" | "dead" | "offline"
    )
}

fn agent_status_rank(a: &FleetAgentSummary) -> (u8, u8) {
    let status = a.status.as_str().trim();
    let ended_rank = if is_agent_ended(status) { 1 } else { 0 };
    let activity_rank = match status {
        "waiting" => 0,
        "processing" | "working" | "running" => 1,
        "idle" => 2,
        _ => 3,
    };
    (ended_rank, activity_rank)
}

pub fn hud(st: &StudioState, h: Host<LiveCtx>) {
    let vp = viewport(h);
    let w = 524.0f32.min((vp[0] - 284.0).max(420.0));
    let h_px = 382.0f32;
    let x = (vp[0] - w - 18.0).max(264.0);
    let y = 18.0f32;
    canvas_card(h, x, y, w, h_px);

    // Calm borderless tonal card with a quiet hairline edge.
    canvas_rect(h, 0.0, 0.0, w, h_px, SURFACE_BG, SURFACE_EDGE, 1.0, 10.0);

    let n_terms = terminal_count(h);
    let n_groups = terminal_group_count(h);
    let n_agents = fleet_agent_count(h);
    let local_grp_buf = local_terminal_group(h);
    let local_grp = local_grp_buf.as_str();

    // Sort fleet agents so live agents always appear ahead of ended ones.
    let mut agents: Vec<FleetAgentSummary> = Vec::with_capacity(n_agents as usize);
    let mut live_agents = 0u32;
    for i in 0..n_agents {
        let a = fleet_agent_info(h, i);
        if !is_agent_ended(a.status.as_str()) {
            live_agents += 1;
        }
        agents.push(a);
    }
    agents.sort_by(|a, b| {
        agent_status_rank(a)
            .cmp(&agent_status_rank(b))
            .then_with(|| b.local.cmp(&a.local))
            .then_with(|| a.name.as_str().cmp(b.name.as_str()))
    });

    // Header
    canvas_text(h, 16.0, 14.0, "TERMINAL & AGENT STUDIO", 13.5, TEXT_HI);
    let counts = format!("{n_terms} termd · {live_agents} live fleet · 0 std::fs");
    canvas_text_clipped(h, 232.0, 15.0, &counts, 11.0, w - 248.0, TEXT_DIM);

    // Primary capability action buttons (calm tonal fills, crisp labels).
    canvas_button(
        h,
        "spawn_labeled",
        14.0,
        40.0,
        148.0,
        28.0,
        "+ Spawn & Label",
        [0.10, 0.22, 0.19, 0.94],
        EMERALD,
    );
    canvas_button(
        h,
        "ping_ledger",
        168.0,
        40.0,
        130.0,
        28.0,
        "IPC -> Ledger",
        [0.11, 0.18, 0.27, 0.94],
        CYAN,
    );
    canvas_button(
        h,
        "spawn_agent",
        304.0,
        40.0,
        128.0,
        28.0,
        "+ Spawn Agent",
        [0.16, 0.14, 0.25, 0.94],
        VIOLET,
    );
    canvas_button(
        h,
        "label_focus",
        438.0,
        40.0,
        72.0,
        28.0,
        "Tag Top",
        [0.20, 0.17, 0.11, 0.94],
        AMBER,
    );

    // Section 1: g3d-termd live directory
    let term_hdr = format!("TERMD DIRECTORY  ·  {local_grp} ({n_groups} grp)");
    canvas_text_clipped(h, 16.0, 78.0, &term_hdr, 10.5, w - 32.0, TEXT_DIM);
    canvas_rect(h, 14.0, 94.0, w - 28.0, 1.0, HAIRLINE, NO_BORDER, 0.0, 0.0);

    let max_terms = n_terms.min(5);
    if max_terms == 0 {
        canvas_text(
            h,
            18.0,
            108.0,
            "No terminals yet — click '+ Spawn & Label' to invoke SpawnTerminal.",
            11.5,
            TEXT_DIM,
        );
    } else {
        for i in 0..max_terms {
            let t = terminal_info(h, i);
            let ry = 100.0 + (i as f32) * 30.0;
            let row_bg = if t.focused {
                SURFACE_FOC
            } else if i % 2 == 1 {
                SURFACE_ALT
            } else {
                SURFACE_SOFT
            };
            canvas_rect(h, 14.0, ry, w - 28.0, 26.0, row_bg, NO_BORDER, 0.0, 6.0);

            // Slim 2px left status indicator bar
            let bar_col = if t.focused {
                EMERALD
            } else if t.open {
                CYAN
            } else {
                AMBER
            };
            canvas_rect(h, 14.0, ry + 4.0, 2.0, 18.0, bar_col, NO_BORDER, 0.0, 1.0);

            let state_tag = if t.focused {
                "FOC"
            } else if t.open {
                "OPN"
            } else {
                "HID"
            };
            canvas_text(h, 24.0, ry + 7.0, state_tag, 10.0, bar_col);

            let label_s = t.label.as_str();
            let title_s = t.title.as_str();
            let id_s = t.termd_id.as_str();
            let primary = if !label_s.is_empty() {
                label_s
            } else if !title_s.is_empty() {
                title_s
            } else {
                id_s
            };
            canvas_text_clipped(h, 56.0, ry + 6.0, primary, 12.0, 186.0, TEXT_HI);

            let meta = if !label_s.is_empty() {
                id_s.to_owned()
            } else {
                format!("{}/{}", t.group.as_str(), id_s)
            };
            canvas_text_clipped(h, 248.0, ry + 7.0, &meta, 10.5, 144.0, TEXT_DIM);

            let focus_id = format!("focus_term:{i}");
            canvas_button(
                h,
                &focus_id,
                398.0,
                ry + 2.0,
                54.0,
                22.0,
                "Focus",
                [0.11, 0.18, 0.26, 0.92],
                CYAN,
            );
            let tag_id = format!("tag_term:{i}");
            canvas_button(
                h,
                &tag_id,
                456.0,
                ry + 2.0,
                50.0,
                22.0,
                "Label",
                [0.12, 0.20, 0.17, 0.92],
                EMERALD,
            );
        }
    }

    // Section 2: Fleet agents snapshot (live agents sorted ahead of ended ones)
    let fy = 258.0f32;
    let f_en = fleet_enabled(h);
    let f_conn = fleet_connected(h);
    let host_buf = fleet_local_host(h);
    let ended_agents = n_agents.saturating_sub(live_agents);
    let fleet_badge = if !f_en {
        "ISOLATED (GLYPH_NO_FLEET=1)".to_owned()
    } else if f_conn {
        if ended_agents > 0 {
            format!(
                "CONNECTED ({}) · {live_agents} live / {ended_agents} ended",
                host_buf.as_str()
            )
        } else {
            format!("CONNECTED ({}) · {live_agents} live", host_buf.as_str())
        }
    } else {
        "STANDBY".to_owned()
    };
    let fleet_hdr = format!("FLEET AGENTS  ·  {fleet_badge}");
    canvas_text_clipped(
        h,
        16.0,
        fy,
        &fleet_hdr,
        10.5,
        w - 32.0,
        if f_conn { EMERALD } else { TEXT_DIM },
    );
    canvas_rect(
        h,
        14.0,
        fy + 16.0,
        w - 28.0,
        66.0,
        SURFACE_SOFT,
        NO_BORDER,
        0.0,
        6.0,
    );

    if agents.is_empty() {
        let msg = if !f_en {
            "Fleet bridge offline in isolated session — SpawnAgent degrades cleanly."
        } else {
            "0 fleet agents reported on bus."
        };
        canvas_text_clipped(h, 24.0, fy + 40.0, msg, 11.0, w - 48.0, TEXT_DIM);
    } else {
        for (idx, a) in agents.iter().take(2).enumerate() {
            let ay = fy + 22.0 + (idx as f32) * 28.0;
            let ended = is_agent_ended(a.status.as_str());
            let bar = if ended { TEXT_DIM } else { EMERALD };
            let txt = if ended { TEXT_DIM } else { TEXT_HI };
            canvas_rect(h, 22.0, ay + 2.0, 2.0, 16.0, bar, NO_BORDER, 0.0, 1.0);
            let row = format!(
                "{}  [{}]  {}  @{}",
                a.name.as_str(),
                a.backend.as_str(),
                a.status.as_str(),
                a.host.as_str()
            );
            canvas_text_clipped(h, 30.0, ay + 3.0, &row, 11.5, w - 52.0, txt);
        }
    }

    // Quiet footer strip
    let foot = format!(
        "tx:{} rx:{} spawned:{}  ·  {}",
        st.ipc_sent, st.ipc_rx, st.spawned_count, st.last_status
    );
    canvas_text_clipped(h, 16.0, h_px - 24.0, &foot, 10.5, w - 32.0, TEXT_MID);
}

pub fn on_event(st: &mut StudioState, h: Host<LiveCtx>) {
    let kind = event_kind(h);
    if kind == EVENT_IPC {
        let sender_buf = event_sender(h);
        let topic_buf = event_topic(h);
        let payload_buf = event_payload(h);
        st.ipc_rx += 1;
        st.last_status = format!(
            "rx {} [{}]: {}",
            sender_buf.as_str(),
            topic_buf.as_str(),
            payload_buf.as_str()
        );
        redraw(h);
        reply(
            h,
            &format!("os_launcher rx#{} topic={}", st.ipc_rx, topic_buf.as_str()),
        );
        return;
    }

    if kind != EVENT_HIT && kind != EVENT_COMMAND {
        return;
    }
    let payload_buf = event_payload(h);
    let cmd = payload_buf.as_str().trim();

    if cmd == "spawn_labeled" || cmd.starts_with("spawn_labeled:") {
        st.spawned_count += 1;
        st.ipc_sent += 1;
        let label = cmd
            .strip_prefix("spawn_labeled:")
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_owned)
            .unwrap_or_else(|| format!("os-shell-{}", st.spawned_count));
        let grp_buf = local_terminal_group(h);
        let grp = grp_buf.as_str();
        let next_terms = terminal_count(h) + 1;

        // Capability syscalls: spawn + label real g3d-termd terminal AND notify headless ipc_ledger in 0 frames!
        spawn_terminal(h, &label, "", "");
        set_terminal_label(h, "", "", &label);
        let ipc_msg = format!("spawned & labeled '{label}' in group '{grp}' (terms={next_terms})");
        send_message(h, "ipc_ledger", "termd.spawn", &ipc_msg);

        st.last_status = format!("spawned '{label}' + IPC -> ipc_ledger");
        notice(h, &format!("Studio spawned '{label}'"), EMERALD);
        reply(h, &ipc_msg);
        redraw(h);
        return;
    }

    if cmd == "ping_ledger" || cmd == "ping_procman" {
        st.ipc_sent += 1;
        let grp_buf = local_terminal_group(h);
        let msg = format!(
            "studio ping #{} ({} termd in '{}', {} fleet)",
            st.ipc_sent,
            terminal_count(h),
            grp_buf.as_str(),
            fleet_agent_count(h)
        );
        send_message(h, "ipc_ledger", "studio.ping", &msg);
        st.last_status = format!("sent studio.ping #{}", st.ipc_sent);
        notice(h, "IPC studio.ping -> ipc_ledger", CYAN);
        reply(h, &msg);
        redraw(h);
        return;
    }

    if cmd == "label_focus" || cmd.starts_with("label_focus:") {
        let label = cmd
            .strip_prefix("label_focus:")
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or("os-studio-top");
        st.ipc_sent += 1;
        set_terminal_label(h, "", "", label);
        let msg = format!("labeled focused terminal -> '{label}'");
        send_message(h, "ipc_ledger", "termd.label", &msg);
        st.last_status = msg.clone();
        notice(h, &msg, AMBER);
        reply(h, &msg);
        redraw(h);
        return;
    }

    if cmd == "spawn_agent" || cmd.starts_with("spawn_agent:") {
        let name = cmd
            .strip_prefix("spawn_agent:")
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or("studio-helper");
        spawn_agent(h, name, "agy", "", "");
        st.ipc_sent += 1;
        let msg = format!("requested fleet agent '{name}'");
        send_message(h, "ipc_ledger", "fleet.spawn", &msg);
        st.last_status = msg.clone();
        reply(h, &msg);
        redraw(h);
        return;
    }

    if let Some(idx_s) = cmd.strip_prefix("focus_term:") {
        if let Ok(idx) = idx_s.parse::<u32>() {
            if idx < terminal_count(h) {
                let t = terminal_info(h, idx);
                let grp = t.group.as_str();
                let tid = t.termd_id.as_str();
                focus_terminal(h, grp, tid);
                st.ipc_sent += 1;
                let shown = if !t.label.is_empty() {
                    t.label.as_str()
                } else {
                    tid
                };
                let msg = format!("focused term '{shown}' ({grp}/{tid})");
                send_message(h, "ipc_ledger", "termd.focus", &msg);
                st.last_status = msg.clone();
                notice(h, &format!("Focus terminal: {shown}"), CYAN);
                reply(h, &msg);
                redraw(h);
                return;
            }
        }
        reply(h, &format!("terminal index out of range: {idx_s}"));
        return;
    }

    if let Some(idx_s) = cmd.strip_prefix("tag_term:") {
        if let Ok(idx) = idx_s.parse::<u32>() {
            if idx < terminal_count(h) {
                let t = terminal_info(h, idx);
                let grp = t.group.as_str();
                let tid = t.termd_id.as_str();
                let new_label = format!("studio-{}", idx + 1);
                set_terminal_label(h, grp, tid, &new_label);
                st.ipc_sent += 1;
                let msg = format!("labeled {grp}/{tid} -> '{new_label}'");
                send_message(h, "ipc_ledger", "termd.label", &msg);
                st.last_status = msg.clone();
                notice(h, &msg, EMERALD);
                reply(h, &msg);
                redraw(h);
                return;
            }
        }
        reply(h, &format!("terminal index out of range: {idx_s}"));
        return;
    }

    if cmd == "status" {
        reply(
            h,
            &format!(
                "terms={} groups={} fleet_enabled={} agents={} spawned={} ipc_sent={} ipc_rx={}",
                terminal_count(h),
                terminal_group_count(h),
                fleet_enabled(h),
                fleet_agent_count(h),
                st.spawned_count,
                st.ipc_sent,
                st.ipc_rx
            ),
        );
        return;
    }

    reply(h, &format!("unknown launcher command: {cmd}"));
}
