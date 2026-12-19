use glyph_live_api::{
    canvas_button, canvas_card, canvas_rect, canvas_text, event_kind, event_payload, focus_window,
    fps, frame_ms, notice, reply, toggle_perspective, viewport, window_count, Host, LiveCtx,
    EVENT_COMMAND, EVENT_HIT,
};

pub struct HudState {
    pub clicks: u32,
    pub mode: u32,
}

pub fn init() -> Box<HudState> {
    Box::new(HudState { clicks: 0, mode: 0 })
}

fn accent_color(mode: u32) -> [f32; 4] {
    match mode % 3 {
        0 => [0.22, 0.78, 0.96, 1.0],
        1 => [0.35, 0.90, 0.55, 1.0],
        _ => [0.98, 0.65, 0.24, 1.0],
    }
}

fn mode_label(mode: u32) -> &'static str {
    match mode % 3 {
        0 => "CYAN",
        1 => "EMERALD",
        _ => "AMBER",
    }
}

fn draw_header(st: &HudState, h: Host<LiveCtx>, accent: [f32; 4]) {
    canvas_rect(
        h,
        0.0,
        0.0,
        340.0,
        118.0,
        [0.06, 0.08, 0.13, 0.94],
        accent,
        2.0,
        10.0,
    );
    canvas_rect(h, 0.0, 0.0, 340.0, 6.0, accent, [0.0; 4], 0.0, 3.0);
    canvas_text(
        h,
        16.0,
        16.0,
        &format!("LIVE RUST HUD  [{}]", mode_label(st.mode)),
        15.0,
        accent,
    );
}

fn draw_metrics(st: &HudState, h: Host<LiveCtx>) {
    let n = window_count(h);
    let cur_fps = fps(h);
    let ms = frame_ms(h);
    canvas_text(
        h,
        16.0,
        42.0,
        &format!(
            "{n} windows  |  {cur_fps:.0} fps ({ms:.1} ms)  |  clicks: {}",
            st.clicks
        ),
        12.5,
        [0.86, 0.90, 0.96, 1.0],
    );
}

fn draw_controls(h: Host<LiveCtx>, accent: [f32; 4]) {
    canvas_button(
        h,
        "cycle_mode",
        16.0,
        74.0,
        146.0,
        30.0,
        "Cycle Accent",
        [0.14, 0.19, 0.28, 1.0],
        accent,
    );
    canvas_button(
        h,
        "toggle_3d",
        176.0,
        74.0,
        148.0,
        30.0,
        "Toggle 3D View",
        [0.14, 0.19, 0.28, 1.0],
        [0.92, 0.95, 1.0, 1.0],
    );
}

pub fn hud(st: &mut HudState, h: Host<LiveCtx>) {
    let vp = viewport(h);
    let card_w = 340.0;
    let card_h = 118.0;
    let x = (vp[0] - card_w - 24.0).max(16.0);
    let y = 20.0;
    canvas_card(h, x, y, card_w, card_h);
    let accent = accent_color(st.mode);
    draw_header(st, h, accent);
    draw_metrics(st, h);
    draw_controls(h, accent);
}

pub fn on_event(st: &mut HudState, h: Host<LiveCtx>) {
    let kind = event_kind(h);
    if kind != EVENT_HIT && kind != EVENT_COMMAND {
        return;
    }
    let payload_buf = event_payload(h);
    let payload = payload_buf.as_str();
    match payload {
        "cycle_mode" => {
            st.clicks += 1;
            st.mode = (st.mode + 1) % 3;
            let msg = format!("hud_card mode={} clicks={}", mode_label(st.mode), st.clicks);
            notice(h, &msg, accent_color(st.mode));
            reply(h, &msg);
        }
        "toggle_3d" => {
            st.clicks += 1;
            toggle_perspective(h);
            let msg = format!("toggled 3D projection (clicks={})", st.clicks);
            notice(h, &msg, [0.40, 0.85, 1.0, 1.0]);
            reply(h, &msg);
        }
        "status" => {
            reply(
                h,
                &format!("mode={} clicks={}", mode_label(st.mode), st.clicks),
            );
        }
        other => {
            if let Some(id_str) = other.strip_prefix("focus:") {
                if let Ok(win_id) = id_str.parse::<u64>() {
                    focus_window(h, win_id);
                    reply(h, &format!("focused window {win_id}"));
                    return;
                }
            }
            reply(h, &format!("unknown command: {other}"));
        }
    }
}
