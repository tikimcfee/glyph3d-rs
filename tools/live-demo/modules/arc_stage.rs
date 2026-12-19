//! Zero-chrome 3D Curved Amphitheater Layout (`arc_stage`)
//!
//! Pure spatial layout resident program (`init`, `arrange`, `on_event`) — zero floating
//! HUD chrome cluttering the workspace. Managed directly from Stage's native Sidebar `Apps`
//! tab (Pause/Resume preserves `arc_deg` & `edits` `Inst` state with 0-frame teardown) and
//! controllable via `stagectl live call arc_stage <widen|flatten|status>`.

use glyph_live_api::{
    event_kind, event_payload, is_perspective, notice, pose_set_window, pose_window,
    pose_window_count, redraw, reply, Host, LiveCtx, EVENT_COMMAND, EVENT_HIT,
};

pub struct ArcState {
    pub arc_deg: f32,
    pub radius: f32,
    pub focus_pop: f32,
    pub edits: u32,
}

pub fn init() -> Box<ArcState> {
    Box::new(ArcState {
        arc_deg: 24.0,
        radius: 1350.0,
        focus_pop: 130.0,
        edits: 0,
    })
}

pub fn arrange(st: &mut ArcState, h: Host<LiveCtx>) {
    let n = pose_window_count(h);
    if n == 0 {
        return;
    }

    // Anchor the curved 3D amphitheater around the workspace's natural horizontal center
    // so windows stay framed cleanly beside the dock in both Ortho and Perspective views.
    let mut sum_cx = 0.0f32;
    let mut sum_y = 0.0f32;
    for i in 0..n {
        let info = pose_window(h, i);
        sum_cx += info.translation[0] + info.size[0] * 0.5;
        sum_y += info.translation[1];
    }
    let anchor_cx = sum_cx / n as f32;
    let anchor_y = sum_y / n as f32;
    let mid = (n as f32 - 1.0) * 0.5;
    let step_rad = st.arc_deg.to_radians();
    let persp = is_perspective(h);

    for i in 0..n {
        let info = pose_window(h, i);
        let slot = i as f32 - mid;
        let angle = slot * step_rad;
        let w = info.size[0].max(1.0);
        let h_px = info.size[1].max(1.0);

        let scale = if info.focused { 1.03 } else { 0.96 };
        let opacity = if info.focused { 1.0 } else { 0.90 };
        let pop = if info.focused { st.focus_pop } else { 0.0 };

        // Place each slab's center on a concave amphitheater cylinder wrapping gently
        // toward the viewer (+Z), then convert center pose back to Stage's top-left anchor.
        let center_x = anchor_cx + angle.sin() * st.radius;
        let center_y = anchor_y - h_px * 0.5 + if info.focused { 14.0 } else { -8.0 };
        let center_z = (1.0 - angle.cos()) * st.radius + pop;

        let yaw = -angle;
        let pitch = if persp && info.focused { 0.04 } else { 0.0 };

        // Rotate local top-left offset (-w/2, +h/2, 0) by yaw around +Y.
        let half_w = w * 0.5 * scale;
        let half_h = h_px * 0.5 * scale;
        let top_left_x = center_x - half_w * yaw.cos();
        let top_left_y = center_y + half_h;
        let top_left_z = center_z + half_w * yaw.sin();

        pose_set_window(
            h, i, top_left_x, top_left_y, top_left_z, yaw, pitch, scale, opacity,
        );
    }
}

pub fn on_event(st: &mut ArcState, h: Host<LiveCtx>) {
    let kind = event_kind(h);
    if kind != EVENT_HIT && kind != EVENT_COMMAND {
        return;
    }
    let payload_buf = event_payload(h);
    let payload = payload_buf.as_str().trim();
    match payload {
        "widen" => {
            st.arc_deg = (st.arc_deg + 8.0).min(48.0);
            st.edits += 1;
            redraw(h);
            let msg = format!("arc_deg={:.0} edits={}", st.arc_deg, st.edits);
            notice(h, &msg, [0.64, 0.48, 0.98, 1.0]);
            reply(h, &msg);
        }
        "flatten" => {
            st.arc_deg = (st.arc_deg - 8.0).max(0.0);
            st.edits += 1;
            redraw(h);
            let msg = format!("arc_deg={:.0} edits={}", st.arc_deg, st.edits);
            notice(h, &msg, [0.64, 0.48, 0.98, 1.0]);
            reply(h, &msg);
        }
        "status" => {
            reply(
                h,
                &format!(
                    "arc_deg={:.0} radius={:.0} pop={:.0} edits={}",
                    st.arc_deg, st.radius, st.focus_pop, st.edits
                ),
            );
        }
        other => {
            reply(h, &format!("unknown arc command: {other}"));
        }
    }
}
