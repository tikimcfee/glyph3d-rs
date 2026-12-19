use glyph_live_api::{
    canvas_card, canvas_rect, canvas_text, fps, viewport, window_count, Host, LiveCtx,
};

/// Minimal M1 thin-slice HUD module (stateless): draws a crisp top-right status card.
pub fn hud(h: Host<LiveCtx>) {
    let vp = viewport(h);
    let w = 320.0;
    let h_px = 78.0;
    let x = (vp[0] - w - 24.0).max(16.0);
    let y = 20.0;
    let accent = [0.22, 0.82, 0.96, 1.0];
    canvas_card(h, x, y, w, h_px);
    canvas_rect(
        h,
        0.0,
        0.0,
        w,
        h_px,
        [0.06, 0.08, 0.14, 0.94],
        accent,
        2.0,
        10.0,
    );
    canvas_rect(h, 0.0, 0.0, w, 5.0, accent, [0.0; 4], 0.0, 2.5);
    canvas_text(h, 14.0, 14.0, "LIVE STAGE M1 HUD", 15.0, accent);
    canvas_text(
        h,
        14.0,
        42.0,
        &format!("windows: {}  |  {:.0} fps", window_count(h), fps(h)),
        12.5,
        [0.88, 0.92, 0.98, 1.0],
    );
}
