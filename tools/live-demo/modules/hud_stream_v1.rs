use glyph_live_api::{
    canvas_card, canvas_rect, canvas_text, viewport, window_count, Host, LiveCtx,
};

pub fn banner_title() -> &'static str {
    "STREAMING MODULE v1"
}

pub fn banner_color() -> [f32; 4] {
    [0.24, 0.72, 0.96, 1.0]
}

pub fn detail_line() -> &'static str {
    "phase 1: initial baseline"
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
        [0.06, 0.08, 0.13, 0.94],
        accent,
        2.0,
        10.0,
    );
    canvas_rect(h, 0.0, 0.0, w, 6.0, accent, [0.0; 4], 0.0, 3.0);
    canvas_text(h, 16.0, 16.0, banner_title(), 15.0, accent);
    canvas_text(h, 16.0, 44.0, detail_line(), 12.5, [0.88, 0.91, 0.96, 1.0]);
    canvas_text(
        h,
        16.0,
        66.0,
        &format!("live windows: {}", window_count(h)),
        12.0,
        [0.64, 0.70, 0.80, 1.0],
    );
}
