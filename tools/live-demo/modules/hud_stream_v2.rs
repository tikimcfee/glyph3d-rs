use glyph_live_api::{
    canvas_card, canvas_rect, canvas_text, viewport, window_count, Host, LiveCtx,
};

pub fn banner_title() -> &'static str {
    "STREAMING MODULE v2 (LIVE!)"
}

pub fn banner_color() -> [f32; 4] {
    [0.28, 0.92, 0.56, 1.0]
}

pub fn detail_line() -> &'static str {
    "phase 2: streamed function-by-function"
}

pub fn hud(h: Host<LiveCtx>) {
    let vp = viewport(h);
    let w = 360.0;
    let h_px = 92.0;
    let x = (vp[0] - w - 24.0).max(16.0);
    let y = 20.0;
    let accent = banner_color();
    canvas_card(h, x, y, w, h_px);
    canvas_rect(
        h,
        0.0,
        0.0,
        w,
        h_px,
        [0.06, 0.11, 0.10, 0.94],
        accent,
        2.0,
        10.0,
    );
    canvas_rect(h, 0.0, 0.0, w, 6.0, accent, [0.0; 4], 0.0, 3.0);
    canvas_text(h, 16.0, 16.0, banner_title(), 15.0, accent);
    canvas_text(h, 16.0, 44.0, detail_line(), 12.5, [0.90, 0.98, 0.92, 1.0]);
    canvas_text(
        h,
        16.0,
        66.0,
        &format!("live windows: {}  [stream complete]", window_count(h)),
        12.0,
        [0.64, 0.86, 0.74, 1.0],
    );
}
