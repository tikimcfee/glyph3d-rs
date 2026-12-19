//! Minimal live 3D Code Cosmos world plugin with first-person flight.
//!
//! Mounts a real source repository directly into Stage's 3D glyph field — zero container
//! windows — rendering millions of real 3D Slug characters natively behind your floating
//! terminals. Drag the sky to look 360° and fly through the codebase with WASD/Space/Q/Shift!

use glyph_live_api::{
    canvas_button, canvas_card, canvas_rect, canvas_text, dt_s, event_kind, event_payload,
    focus_world, notice, redraw, reply, request_tick, time_s, viewport, world_camera, world_clear,
    world_cube, world_env, world_glyph_count, world_group_count, world_input_boost,
    world_input_focused, world_input_look, world_input_move, world_input_scroll, world_mount_repo,
    world_scene_center, world_scene_fit, Host, LiveCtx, EVENT_COMMAND, EVENT_HIT, WORLD_ENV_GROUND,
    WORLD_LAYOUT_CARREL, WORLD_LAYOUT_LIBRARY, WORLD_LAYOUT_SHELF,
};

pub struct CosmosState {
    pub repo_path: String,
    pub layout: u32,
    pub orbit: bool,
    pub free_fly: bool,
    pub world_focused: bool,
    pub zoom: f32,
    pub angle: f32,
    pub eye: [f32; 3],
    pub yaw: f32,
    pub pitch: f32,
    pub vel: [f32; 3],
    pub last_glyphs: u32,
    pub last_groups: u32,
}

pub fn init() -> Box<CosmosState> {
    Box::new(CosmosState {
        repo_path: ".".to_owned(),
        layout: WORLD_LAYOUT_SHELF,
        orbit: true,
        free_fly: false,
        world_focused: false,
        zoom: 0.72,
        angle: 0.25,
        eye: [0.0, 20.0, 200.0],
        yaw: 0.0,
        pitch: 0.0,
        vel: [0.0; 3],
        last_glyphs: 0,
        last_groups: 0,
    })
}

pub fn world(st: &mut CosmosState, h: Host<LiveCtx>) {
    let dt = dt_s(h);
    let t = time_s(h);
    st.world_focused = world_input_focused(h);
    world_clear(h, 0.032, 0.044, 0.068, 1.0);
    world_env(h, WORLD_ENV_GROUND, false, 0.0);
    world_mount_repo(h, &st.repo_path, st.layout);
    request_tick(h);

    st.last_glyphs = world_glyph_count(h);
    st.last_groups = world_group_count(h);

    let c = world_scene_center(h);
    let fit = world_scene_fit(h).max(60.0);
    let dist = (fit * st.zoom).max(40.0);

    let mv = world_input_move(h);
    let look = world_input_look(h);
    let scroll = world_input_scroll(h);
    if mv[0].abs() > 0.0
        || mv[1].abs() > 0.0
        || mv[2].abs() > 0.0
        || look[0].abs() > 1e-6
        || look[1].abs() > 1e-6
        || scroll.abs() > 1e-4
    {
        st.free_fly = true;
    }

    if !st.free_fly {
        if st.orbit {
            st.angle += dt * 0.16;
        }
        st.eye = [
            c[0] + st.angle.sin() * dist * 0.65,
            c[1] + dist * 0.14 + (t * 0.45).sin() * (dist * 0.03),
            c[2] + st.angle.cos() * dist,
        ];
        let dx = c[0] - st.eye[0];
        let dy = c[1] - st.eye[1];
        let dz = c[2] - st.eye[2];
        let horiz = (dx * dx + dz * dz).sqrt().max(1e-6);
        st.yaw = dx.atan2(-dz);
        st.pitch = dy.atan2(horiz).clamp(-1.48, 1.48);
    } else {
        st.yaw += look[0];
        st.pitch = (st.pitch - look[1]).clamp(-1.48, 1.48);
        let (sy, cy) = st.yaw.sin_cos();
        let (sp, cp) = st.pitch.sin_cos();
        let fwd = [sy * cp, sp, -cy * cp];
        let right = [cy, 0.0, sy];
        let speed = (fit * 0.28).max(60.0) * if world_input_boost(h) { 3.0 } else { 1.0 };
        let damp = (1.0 - (-dt * 9.5).exp()).clamp(0.05, 1.0);
        let target = [
            (right[0] * mv[0] + fwd[0] * mv[2]) * speed,
            (mv[1] + fwd[1] * mv[2]) * speed,
            (right[2] * mv[0] + fwd[2] * mv[2]) * speed,
        ];
        for i in 0..3 {
            st.vel[i] += (target[i] - st.vel[i]) * damp;
            st.eye[i] += st.vel[i] * dt + fwd[i] * scroll * speed * 0.22;
        }
    }

    world_camera(h, st.eye[0], st.eye[1], st.eye[2], st.yaw, st.pitch);

    let ring_r = (dist * 0.55).max(30.0);
    for i in 0..16 {
        let a = (i as f32) * (6.283_185_5 / 16.0) + t * 0.12;
        let bx = c[0] + a.cos() * ring_r;
        let bz = c[2] + a.sin() * ring_r;
        let by = c[1] + ((i as f32) * 0.7 + t).sin() * 8.0;
        let accent = if i % 2 == 0 {
            [0.22, 0.85, 1.0, 0.78]
        } else {
            [0.46, 0.70, 0.95, 0.65]
        };
        world_cube(h, bx, by, bz, 2.2, 2.2, 2.2, a, t * 0.6, 0.0, accent, false);
    }
}

pub fn hud(st: &CosmosState, h: Host<LiveCtx>) {
    let vp = viewport(h);
    let w = 390.0f32;
    let h_px = 108.0f32;
    canvas_card(h, (vp[0] - w - 20.0).max(20.0), 16.0, w, h_px);
    let border = if st.world_focused {
        [0.20, 0.83, 0.60, 0.85]
    } else {
        [0.22, 0.85, 1.0, 0.72]
    };
    canvas_rect(
        h,
        0.0,
        0.0,
        w,
        h_px,
        [0.07, 0.09, 0.13, 0.90],
        border,
        1.5,
        10.0,
    );
    canvas_text(h, 14.0, 10.0, "LIVE REPO COSMOS", 14.0, border);
    let layout_name = match st.layout {
        WORLD_LAYOUT_CARREL => "Carrel",
        WORLD_LAYOUT_LIBRARY => "Library",
        _ => "Shelf",
    };
    let stats = format!(
        "{:.2}M glyphs · {} files · {}",
        st.last_glyphs as f64 / 1_000_000.0,
        st.last_groups,
        layout_name
    );
    canvas_text(h, 14.0, 32.0, &stats, 12.0, [0.91, 0.93, 0.97, 0.95]);
    canvas_button(
        h,
        "fps",
        14.0,
        62.0,
        116.0,
        30.0,
        if st.world_focused {
            "FPS: ON (Esc)"
        } else {
            "FPS Fly"
        },
        [0.12, 0.24, 0.22, 0.95],
        [0.20, 0.83, 0.60, 1.0],
    );
    canvas_button(
        h,
        "orbit",
        138.0,
        62.0,
        74.0,
        30.0,
        "Orbit",
        [0.14, 0.22, 0.34, 0.95],
        [0.92, 0.96, 1.0, 1.0],
    );
    canvas_button(
        h,
        "layout",
        220.0,
        62.0,
        82.0,
        30.0,
        "Layout",
        [0.14, 0.22, 0.34, 0.95],
        [0.22, 0.85, 1.0, 1.0],
    );
    canvas_button(
        h,
        "zoom_in",
        310.0,
        62.0,
        66.0,
        30.0,
        "Zoom+",
        [0.14, 0.22, 0.34, 0.95],
        [0.92, 0.96, 1.0, 1.0],
    );
}

pub fn on_event(st: &mut CosmosState, h: Host<LiveCtx>) {
    let kind = event_kind(h);
    if kind != EVENT_HIT && kind != EVENT_COMMAND {
        return;
    }
    let payload_buf = event_payload(h);
    let payload = payload_buf.as_str();
    match payload.trim() {
        "fps" => {
            let next = !st.world_focused;
            st.world_focused = next;
            if next {
                st.free_fly = true;
            }
            focus_world(h, next);
        }
        "orbit" => {
            st.free_fly = false;
            st.orbit = !st.orbit;
        }
        "layout" => {
            st.free_fly = false;
            st.layout = (st.layout + 1) % 3;
        }
        "zoom_in" => st.zoom = (st.zoom * 0.72).max(0.10),
        "zoom_out" => st.zoom = (st.zoom * 1.32).min(2.4),
        other if other.starts_with('/') => {
            st.repo_path = other.to_owned();
            st.free_fly = false;
            notice(h, &format!("mounting repo {other}"), [0.22, 0.85, 1.0, 1.0]);
        }
        _ => {}
    }
    redraw(h);
    reply(
        h,
        &format!(
            "repo={} layout={} free_fly={} focused={}",
            st.repo_path, st.layout, st.free_fly, st.world_focused
        ),
    );
}
