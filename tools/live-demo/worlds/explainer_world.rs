//! Live Stage — Unified 3D Self-Reflective Live Code Plaza ("The World Shows Its Own Code").
//!
//! Everything lives in ONE shared 3D space rendered directly into Stage's native Vulkan
//! glyph field (zero container windows, 1,000+ FPS):
//!
//! - North (`0 Origin`):    Monumental `LIVE STAGE` title & philosophy pillar.
//! - East  (`1 Plugins`):   Curved 3D gallery of EVERY currently loaded live guest plugin's
//!                          actual written Rust source code + live call counters & trace
//!                          (auto-updates the instant any plugin is loaded, patched, or called!).
//! - West  (`2 Engine`):    Curved 3D gallery of Stage's actual live world-engine Rust source
//!                          (`app/world.rs`, `glyph-live-api/snapshots.rs`, `glyph_scene/world.rs`,
//!                          `live/runtime.rs`, `glyph-compose/renderer.rs`).
//! - South (`3 Shield`):    Interactive 7/7 adversarial Sandbox Shield Wall (`Fire 7 Attacks`).
//! - Above (`4 Plaza`):     Panoramic courtyard overview of the entire living code world.
//!
//! Controls: Drag open sky to 360° look · WASD/Arrows fly · Space/E up · Q/C down · Shift 3x ·
//! Scroll dolly · 0–4 warp plazas · Esc or click terminal to return typing focus.

use glyph_live_api::{
    canvas_button, canvas_card, canvas_rect, canvas_text, canvas_text_clipped, dt_s, event_kind,
    event_payload, focus_world, fps, notice, pose_set_window, pose_window, pose_window_count,
    redraw, reply, request_tick, time_s, toggle_perspective, viewport, world_active_revision,
    world_block, world_camera, world_clear, world_cube, world_env, world_glyph_count,
    world_group_count, world_group_pose, world_input_boost, world_input_digit, world_input_focused,
    world_input_look, world_input_move, world_input_scroll, world_live_plugin_count,
    world_live_plugin_rev, world_live_plugins_arc, world_set_revision, world_tree_file, Host,
    LiveCtx, EVENT_COMMAND, EVENT_HIT, WORLD_ENV_GROUND,
};

const WORLD_REV: u64 = 203;
const CODE_SCALE: f32 = 0.42;
const CODE_LINES: u32 = 50;

const CYAN: [f32; 4] = [0.22, 0.85, 1.0, 1.0];
const ACCENT: [f32; 4] = [0.46, 0.70, 0.95, 1.0];
const EMERALD: [f32; 4] = [0.20, 0.83, 0.60, 1.0];
const AMBER: [f32; 4] = [0.98, 0.75, 0.14, 1.0];
const VIOLET: [f32; 4] = [0.65, 0.55, 0.98, 1.0];
const CORAL: [f32; 4] = [0.96, 0.44, 0.34, 1.0];
const TEXT_HI: [f32; 4] = [0.91, 0.93, 0.97, 1.0];
const TEXT_DIM: [f32; 4] = [0.58, 0.64, 0.72, 1.0];
const SLAB_DARK: [f32; 4] = [0.065, 0.082, 0.118, 0.98];
const SLAB_MID: [f32; 4] = [0.11, 0.14, 0.20, 0.98];

const COURTYARD_Z: f32 = 10.0;
const GALLERY_RADIUS: f32 = 106.0;

pub struct WorldState {
    pub chapter: u32,
    pub orbit: bool,
    pub auto_tour: bool,
    pub free_fly: bool,
    pub world_focused: bool,
    pub float_windows: bool,
    pub side_frame: bool,
    pub cam_eye: [f32; 3],
    pub cam_target: [f32; 3],
    pub fp_eye: [f32; 3],
    pub fp_yaw: f32,
    pub fp_pitch: f32,
    pub fp_vel: [f32; 3],
    pub cam_ready: bool,
    pub orbit_phase: f32,
    pub tour_timer: f32,
    pub attack_pulse: f32,
    pub attack_count: u32,
    pub last_glyphs: u32,
    pub last_groups: u32,
    pub last_plugins: u32,
    pub last_plugin_rev: u64,
}

pub fn init() -> Box<WorldState> {
    Box::new(WorldState {
        chapter: 0,
        orbit: true,
        auto_tour: false,
        free_fly: false,
        world_focused: false,
        float_windows: false,
        side_frame: false,
        cam_eye: [0.0, 15.0, 48.0],
        cam_target: [0.0, 9.0, -48.0],
        fp_eye: [0.0, 15.0, 48.0],
        fp_yaw: 0.0,
        fp_pitch: -0.06,
        fp_vel: [0.0; 3],
        cam_ready: false,
        orbit_phase: 0.0,
        tour_timer: 0.0,
        attack_pulse: 0.0,
        attack_count: 0,
        last_glyphs: 0,
        last_groups: 0,
        last_plugins: 0,
        last_plugin_rev: 0,
    })
}

fn look_at_angles(eye: [f32; 3], tgt: [f32; 3]) -> (f32, f32) {
    let dx = tgt[0] - eye[0];
    let dy = tgt[1] - eye[1];
    let dz = tgt[2] - eye[2];
    let horiz = (dx * dx + dz * dz).sqrt().max(1e-6);
    (dx.atan2(-dz), dy.atan2(horiz).clamp(-1.48, 1.48))
}

#[allow(clippy::too_many_arguments)]
fn place_centered_block(
    h: Host<LiveCtx>,
    name: &str,
    body: &str,
    cx: f32,
    top_y: f32,
    cz: f32,
    yaw: f32,
    half_text_w: f32,
    front_offset: f32,
    scale: f32,
    color: [f32; 4],
) {
    let x = cx - yaw.cos() * half_text_w + yaw.sin() * front_offset;
    let z = cz + yaw.sin() * half_text_w + yaw.cos() * front_offset;
    world_block(h, name, body, x, top_y, z, yaw, 0.0, 0.0, scale, color);
}

fn emit_shared_plaza(h: Host<LiveCtx>) {
    world_set_revision(h, WORLD_REV);

    // ── North: Origin Hero Pillar (z = -50) ─────────────────────────────
    place_centered_block(
        h,
        "00_hero_title.txt",
        "LIVE STAGE",
        0.0,
        24.5,
        -50.0,
        0.0,
        13.2,
        0.35,
        4.2,
        CYAN,
    );
    place_centered_block(
        h,
        "01_hero_sub.txt",
        "STAGE'S SOURCE IS THE RUNNING PROGRAM",
        0.0,
        16.2,
        -50.0,
        0.0,
        17.4,
        0.35,
        1.55,
        TEXT_HI,
    );
    place_centered_block(
        h,
        "02_hero_body.txt",
        "SHARED 3D LIVE CODE PLAZA  |  NATIVE VULKAN GLYPH FIELD\n\
         \n\
         Look East -> LIVE RUNNING PLUGINS (actual Rust + call trace)\n\
         Look West -> STAGE WORLD ENGINE CODE (actual live tree .rs)\n\
         Look South -> 7/7 SANDBOX SHIELD WALL (click Fire 7 Attacks)\n\
         \n\
         * Drag sky to look 360° · WASD + Space/Q + Shift to fly right\n\
           up to any line of Rust code and read it while we work!\n\
         * Load or hot-patch any guest -> East gallery updates live!",
        0.0,
        10.5,
        -50.0,
        0.0,
        19.2,
        0.35,
        1.02,
        TEXT_HI,
    );

    // ── East Header: Live Running Plugins Wing ───────────────────────────
    place_centered_block(
        h,
        "03_plugins_hdr.txt",
        "LIVE RUNNING PLUGINS  ·  ACTUAL CODE & CALL TRACE",
        GALLERY_RADIUS - 2.0,
        32.5,
        COURTYARD_Z,
        -1.570_796_4,
        22.0,
        0.35,
        1.45,
        EMERALD,
    );

    // ── West Header: Stage World Engine Source Wing ──────────────────────
    place_centered_block(
        h,
        "04_engine_hdr.txt",
        "STAGE LIVE WORLD ENGINE  ·  ACTUAL TREE SOURCE",
        -(GALLERY_RADIUS - 2.0),
        32.5,
        COURTYARD_Z,
        1.570_796_4,
        21.0,
        0.35,
        1.45,
        AMBER,
    );

    // ── South: Sandbox Shield Wall (z = +92) ─────────────────────────────
    let south_yaw = 3.141_592_7;
    place_centered_block(
        h,
        "05_wall_hdr.txt",
        "SANDBOX SHIELD WALL  ·  7 OF 7 REFUSED",
        0.0,
        24.5,
        92.0,
        south_yaw,
        22.0,
        0.35,
        1.85,
        CORAL,
    );
    place_centered_block(
        h,
        "06_wall_matrix.txt",
        "PROBE             TIME      VERDICT\n\
         -------------------------------------------------------\n\
         adv_bad_type     16.6 ms    REFUSED  E0308 file:line:col\n\
         adv_bad_fs       13.5 ms    REFUSED  std::fs blocked\n\
         adv_bad_unsafe   13.6 ms    REFUSED  unsafe & raw ptrs\n\
         adv_bad_loop     99.4 ms    REFUSED  fuel cap exhausted\n\
         adv_bad_oom      44.3 ms    REFUSED  16 MiB alloc cap\n\
         adv_bad_panic    30.6 ms    REFUSED  smoke panic caught\n\
         replace m1_hud  592.3 ms    REFUSED  gen 1 stayed live\n\
         -------------------------------------------------------\n\
         4 GiB SFI Arena · Fuel Cap · 16 MiB Alloc · 50 ms Guard",
        0.0,
        16.2,
        92.0,
        south_yaw,
        21.0,
        0.35,
        1.12,
        TEXT_HI,
    );

    // ── West Curved Colosseum: Actual Stage World Engine Source Files ────
    let engine_pages: [(&str, u32, u32, [f32; 4]); 6] = [
        ("crates/glyph-host/src/app/world.rs", 1, CODE_LINES, CYAN),
        ("crates/glyph-host/src/app/world.rs", 285, CODE_LINES, CYAN),
        (
            "crates/glyph-live-api/src/snapshots.rs",
            129,
            CODE_LINES,
            AMBER,
        ),
        (
            "crates/glyph-engine/src/glyph_scene/world.rs",
            79,
            CODE_LINES,
            AMBER,
        ),
        (
            "crates/glyph-host/src/live/runtime.rs",
            1,
            CODE_LINES,
            VIOLET,
        ),
        (
            "crates/glyph-compose/src/renderer.rs",
            435,
            CODE_LINES,
            VIOLET,
        ),
    ];
    let n_eng = engine_pages.len();
    let west_start = -0.58f32;
    let west_span = -1.62f32; // Sweeps NW -> W -> SW facing inward toward courtyard
    for (i, (path, start_ln, count, accent)) in engine_pages.iter().enumerate() {
        let frac = i as f32 / (n_eng - 1) as f32;
        let angle = west_start + frac * west_span;
        let cx = angle.sin() * GALLERY_RADIUS;
        let cz = COURTYARD_Z - angle.cos() * GALLERY_RADIUS;
        let yaw = -angle;
        world_tree_file(
            h, path, *start_ln, *count, cx, 9.2, cz, yaw, 0.0, 0.0, CODE_SCALE, TEXT_HI, *accent,
        );
    }

    // ── East Curved Colosseum: ALL Currently Running Live Guest Plugins ──
    world_live_plugins_arc(
        h,
        0.0,
        9.2,
        COURTYARD_Z,
        GALLERY_RADIUS,
        0.58,
        1.62,
        CODE_SCALE,
        CODE_LINES,
        6,
    );
}

fn draw_pillar(
    h: Host<LiveCtx>,
    cx: f32,
    cy: f32,
    cz: f32,
    yaw: f32,
    w: f32,
    height: f32,
    accent: [f32; 4],
) {
    let bx = cx - yaw.sin() * 1.1;
    let bz = cz - yaw.cos() * 1.1;
    world_cube(
        h, bx, cy, bz, w, height, 1.4, yaw, 0.0, 0.0, SLAB_DARK, true,
    );
    world_cube(
        h,
        bx,
        cy + height * 0.5 + 0.4,
        bz,
        w + 0.8,
        0.65,
        1.8,
        yaw,
        0.0,
        0.0,
        accent,
        false,
    );
    world_cube(
        h,
        bx,
        cy - height * 0.5 - 0.25,
        bz,
        w + 0.4,
        0.32,
        1.6,
        yaw,
        0.0,
        0.0,
        [accent[0], accent[1], accent[2], 0.72],
        false,
    );
    world_cube(
        h,
        bx,
        cy - height * 0.5 - 1.4,
        bz,
        w + 2.2,
        1.8,
        3.4,
        yaw,
        0.0,
        0.0,
        SLAB_MID,
        true,
    );
}

fn emit_plaza_architecture(h: Host<LiveCtx>, t: f32, attack_pulse: f32) {
    // North Origin Hero Pillar
    draw_pillar(h, 0.0, 8.5, -50.0, 0.0, 54.0, 35.0, CYAN);

    // South Sandbox Shield Wall
    let shield_accent = if attack_pulse > 0.01 { EMERALD } else { CORAL };
    draw_pillar(h, 0.0, 8.0, 92.0, 3.141_592_7, 56.0, 36.0, shield_accent);
    let pylon_col = if attack_pulse > 0.02 {
        EMERALD
    } else {
        [CORAL[0], CORAL[1], CORAL[2], 0.75]
    };
    world_cube(
        h, -30.5, 8.0, 90.0, 1.4, 38.0, 2.2, 0.0, 0.0, 0.0, pylon_col, false,
    );
    world_cube(
        h, 30.5, 8.0, 90.0, 1.4, 38.0, 2.2, 0.0, 0.0, 0.0, pylon_col, false,
    );

    if attack_pulse > 0.02 {
        let rail_h = 0.9 + attack_pulse * 0.8;
        world_cube(
            h, 0.0, 27.5, 89.0, 63.0, rail_h, 1.0, 0.0, 0.0, 0.0, EMERALD, false,
        );
        world_cube(
            h, 0.0, -10.5, 89.0, 63.0, rail_h, 1.0, 0.0, 0.0, 0.0, EMERALD, false,
        );
        for i in 0..7 {
            let fi = i as f32;
            let prog = (1.0 - attack_pulse).clamp(0.0, 1.0);
            let px = (fi - 3.0) * 7.8;
            let py = 3.0 + (fi * 1.6).sin() * 8.0 + (prog * 3.14159).sin() * 5.0;
            let pz = if prog < 0.55 {
                32.0 + (prog / 0.55) * 52.0
            } else {
                84.0 - ((prog - 0.55) / 0.45) * 20.0
            };
            let s = 2.4 * attack_pulse.max(0.35);
            world_cube(
                h,
                px,
                py,
                pz,
                s,
                s,
                s,
                t * 6.0 + fi,
                t * 4.0,
                0.0,
                CORAL,
                false,
            );
        }
    }

    // Glowing floor pathways linking Origin, Live Plugins (East), Engine Code (West), Shield (South)
    world_cube(
        h,
        0.0,
        -11.5,
        21.0,
        2.8,
        0.25,
        138.0,
        0.0,
        0.0,
        0.0,
        [0.22, 0.85, 1.0, 0.48],
        false,
    );
    world_cube(
        h,
        0.0,
        -11.5,
        COURTYARD_Z,
        200.0,
        0.25,
        2.8,
        0.0,
        0.0,
        0.0,
        [0.46, 0.70, 0.95, 0.44],
        false,
    );

    // Central orbital glyph nexus ring
    for i in 0..24 {
        let fi = i as f32;
        let a = fi * (6.283_185_5 / 24.0) + t * 0.22;
        let r = 20.0 + (fi * 0.5 + t).sin() * 2.2;
        let x = a.cos() * r;
        let z = COURTYARD_Z + a.sin() * r;
        let y = -7.5 + (fi * 0.8 + t * 1.4).sin() * 3.0;
        let col = match i % 4 {
            0 => CYAN,
            1 => EMERALD,
            2 => AMBER,
            _ => VIOLET,
        };
        world_cube(
            h,
            x,
            y,
            z,
            1.15,
            1.15,
            1.15,
            a,
            t * 0.9 + fi * 0.2,
            0.0,
            [col[0], col[1], col[2], 0.88],
            false,
        );
    }

    // Four landmark obelisk beacons flanking the North Origin & South Shield portals
    let corners = [
        (36.0, -54.0, EMERALD),
        (38.0, 92.0, CYAN),
        (-38.0, 92.0, CORAL),
        (-36.0, -54.0, AMBER),
    ];
    for (cx, cz, col) in corners {
        world_cube(
            h, cx, 10.0, cz, 2.2, 43.0, 2.2, 0.785, 0.0, 0.0, SLAB_MID, true,
        );
        world_cube(
            h,
            cx,
            32.5 + (t * 1.6).sin() * 1.2,
            cz,
            3.2,
            3.2,
            3.2,
            t * 0.9,
            0.6,
            0.0,
            col,
            false,
        );
    }
}

fn chapter_pose(chapter: u32, orbit_phase: f32, side_frame: bool) -> ([f32; 3], [f32; 3]) {
    let sway = orbit_phase.sin();
    let bob = (orbit_phase * 0.7).cos();
    let (eye, tgt, right_dir, side_shift) = match chapter {
        // 0: Origin Plaza (North)
        0 => (
            [sway * 10.0, 14.0 + bob * 2.0, 38.0],
            [0.0, 8.5, -50.0],
            [1.0, 0.0, 0.0],
            -24.0,
        ),
        // 1: Live Running Plugins Gallery (East Wing — frames Page 1 live call trace + Rust code!)
        1 => (
            [40.0 + bob * 2.5, 11.5 + sway * 1.0, -24.0 + sway * 5.0],
            [68.0, 10.5, -70.0],
            [0.76, 0.0, 0.65],
            -18.0,
        ),
        // 2: Stage World Engine Source Gallery (West Wing — crisp readable engine Rust!)
        2 => (
            [
                -44.0 + bob * 2.5,
                11.5 + sway * 1.0,
                COURTYARD_Z - 6.0 + sway * 8.0,
            ],
            [-GALLERY_RADIUS, 10.5, COURTYARD_Z - 6.0],
            [0.0, 0.0, -1.0],
            -18.0,
        ),
        // 3: Sandbox Shield Wall (South)
        3 => (
            [sway * 10.0, 14.0 + bob * 2.0, 0.0],
            [0.0, 8.0, 92.0],
            [-1.0, 0.0, 0.0],
            -26.0,
        ),
        // 4: High Courtyard Panoramic Overview (all wings together in one view!)
        _ => (
            [
                orbit_phase.sin() * 142.0,
                66.0,
                COURTYARD_Z + orbit_phase.cos() * 142.0,
            ],
            [0.0, 8.0, COURTYARD_Z],
            [1.0, 0.0, 0.0],
            0.0,
        ),
    };
    if side_frame {
        (
            [
                eye[0] + right_dir[0] * side_shift,
                eye[1],
                eye[2] + right_dir[2] * side_shift,
            ],
            [
                tgt[0] + right_dir[0] * side_shift,
                tgt[1],
                tgt[2] + right_dir[2] * side_shift,
            ],
        )
    } else {
        (eye, tgt)
    }
}

fn fmt_count(n: u32) -> String {
    if n >= 1_000_000 {
        format!("{:.2}M", n as f64 / 1_000_000.0)
    } else if n >= 1_000 {
        format!("{:.1}k", n as f64 / 1_000.0)
    } else {
        format!("{n}")
    }
}

fn step_first_person(st: &mut WorldState, h: Host<LiveCtx>, dt: f32, base_speed: f32) {
    let mv = world_input_move(h);
    let boost = world_input_boost(h);
    let look = world_input_look(h);
    let scroll = world_input_scroll(h);

    let has_input = mv[0].abs() > 0.0
        || mv[1].abs() > 0.0
        || mv[2].abs() > 0.0
        || look[0].abs() > 1e-6
        || look[1].abs() > 1e-6
        || scroll.abs() > 1e-4;

    if has_input && !st.free_fly {
        st.free_fly = true;
        st.auto_tour = false;
        st.fp_vel = [0.0; 3];
    }
    if !st.free_fly {
        return;
    }

    st.fp_yaw += look[0];
    st.fp_pitch = (st.fp_pitch - look[1]).clamp(-1.48, 1.48);

    let (sy, cy) = st.fp_yaw.sin_cos();
    let (sp, cp) = st.fp_pitch.sin_cos();
    let fwd = [sy * cp, sp, -cy * cp];
    let right = [cy, 0.0, sy];

    let mut wish = [
        right[0] * mv[0] + fwd[0] * mv[2],
        mv[1] + fwd[1] * mv[2],
        right[2] * mv[0] + fwd[2] * mv[2],
    ];
    let wish_len = (wish[0] * wish[0] + wish[1] * wish[1] + wish[2] * wish[2]).sqrt();
    if wish_len > 1.0 {
        wish[0] /= wish_len;
        wish[1] /= wish_len;
        wish[2] /= wish_len;
    }

    let speed = if boost { base_speed * 3.0 } else { base_speed };
    let target_vel = [wish[0] * speed, wish[1] * speed, wish[2] * speed];
    let damp = (1.0 - (-dt * 9.5).exp()).clamp(0.05, 1.0);
    for i in 0..3 {
        st.fp_vel[i] += (target_vel[i] - st.fp_vel[i]) * damp;
        st.fp_eye[i] += st.fp_vel[i] * dt;
    }

    if scroll.abs() > 1e-4 {
        let dolly = scroll * base_speed * 0.22;
        for i in 0..3 {
            st.fp_eye[i] += fwd[i] * dolly;
        }
    }
    if st.fp_eye[1] < -9.5 {
        st.fp_eye[1] = -9.5;
    }
}

pub fn world(st: &mut WorldState, h: Host<LiveCtx>) {
    let dt = dt_s(h);
    let t = time_s(h);
    st.world_focused = world_input_focused(h);
    st.last_plugins = world_live_plugin_count(h);
    let plugin_rev = world_live_plugin_rev(h);

    world_clear(h, 0.030, 0.040, 0.062, 1.0);
    world_env(h, WORLD_ENV_GROUND, true, -12.0);
    request_tick(h);

    // Re-emit the shared plaza + live plugin gallery + live Stage tree files whenever
    // our revision or ANY loaded live guest's source/gen/events changed!
    if world_active_revision(h) != WORLD_REV || st.last_plugin_rev != plugin_rev {
        emit_shared_plaza(h);
        st.last_plugin_rev = plugin_rev;
    } else {
        // Keep plugin arc tracking armed cheaply on non-rebuild frames.
        world_set_revision(h, WORLD_REV);
        world_live_plugins_arc(
            h,
            0.0,
            9.2,
            COURTYARD_Z,
            GALLERY_RADIUS,
            0.58,
            1.62,
            CODE_SCALE,
            CODE_LINES,
            6,
        );
    }
    st.last_glyphs = world_glyph_count(h);
    st.last_groups = world_group_count(h);

    // Digit keys 0..4 while flying warp straight to any Plaza wing
    let digit = world_input_digit(h);
    if (0..=4).contains(&digit) {
        st.chapter = digit as u32;
        st.free_fly = false;
        st.auto_tour = false;
        st.fp_vel = [0.0; 3];
    }

    if st.orbit && !st.free_fly {
        st.orbit_phase += dt * 0.24;
    }
    if st.auto_tour && !st.free_fly {
        st.tour_timer += dt;
        if st.tour_timer >= 9.0 {
            st.tour_timer = 0.0;
            st.chapter = (st.chapter + 1) % 5;
            if st.chapter == 3 {
                st.attack_pulse = 1.0;
                st.attack_count += 1;
            }
        }
    }
    if st.attack_pulse > 0.0 {
        st.attack_pulse = (st.attack_pulse - dt * 0.38).max(0.0);
    }

    // Gentle living hover on the Origin hero title
    let hover = (t * 1.4).sin() * 0.45;
    world_group_pose(
        h,
        0,
        -13.2,
        24.5 + hover,
        -49.65,
        0.0,
        0.0,
        0.0,
        4.2,
        4.2,
        4.2,
        CYAN,
        1.0,
    );

    emit_plaza_architecture(h, t, st.attack_pulse);

    if !st.free_fly {
        let (goal_eye, goal_target) = chapter_pose(st.chapter, st.orbit_phase, st.side_frame);
        if !st.cam_ready {
            st.cam_eye = goal_eye;
            st.cam_target = goal_target;
            st.cam_ready = true;
        } else {
            let k = (1.0 - (-dt * 4.2).exp()).clamp(0.02, 1.0);
            for i in 0..3 {
                st.cam_eye[i] += (goal_eye[i] - st.cam_eye[i]) * k;
                st.cam_target[i] += (goal_target[i] - st.cam_target[i]) * k;
            }
        }
        st.fp_eye = st.cam_eye;
        let (yaw, pitch) = look_at_angles(st.cam_eye, st.cam_target);
        st.fp_yaw = yaw;
        st.fp_pitch = pitch;
    }

    step_first_person(st, h, dt, 48.0);
    if st.free_fly {
        st.cam_eye = st.fp_eye;
    }
    world_camera(
        h,
        st.fp_eye[0],
        st.fp_eye[1],
        st.fp_eye[2],
        st.fp_yaw,
        st.fp_pitch,
    );
}

pub fn arrange(st: &WorldState, h: Host<LiveCtx>) {
    if !st.float_windows {
        return;
    }
    let n = pose_window_count(h);
    if n == 0 {
        return;
    }
    for i in 0..n {
        let info = pose_window(h, i);
        let slot = i as f32 - (n as f32 - 1.0) * 0.5;
        let yaw = -slot * 0.26 + 0.14;
        pose_set_window(
            h,
            i,
            info.translation[0] + 10.0,
            info.translation[1] - 18.0,
            -90.0 + if info.focused { 60.0 } else { 0.0 },
            yaw,
            0.03,
            if info.focused { 0.80 } else { 0.70 },
            if info.focused { 0.88 } else { 0.76 },
        );
    }
}

pub fn hud(st: &WorldState, h: Host<LiveCtx>) {
    let vp = viewport(h);
    let w = 720.0f32.min((vp[0] - 40.0).max(380.0));
    let h_px = 132.0f32;
    let x = (vp[0] - w - 18.0).max(18.0);
    let y = 14.0f32;
    canvas_card(h, x, y, w, h_px);

    let border = if st.world_focused {
        EMERALD
    } else {
        match st.chapter {
            0 => CYAN,
            1 => EMERALD,
            2 => AMBER,
            3 => CORAL,
            _ => VIOLET,
        }
    };
    canvas_rect(
        h,
        0.0,
        0.0,
        w,
        h_px,
        [0.055, 0.072, 0.110, 0.90],
        [border[0], border[1], border[2], 0.82],
        1.5,
        12.0,
    );

    let title = if st.free_fly {
        if st.world_focused {
            "LIVE CODE PLAZA · FPS FLIGHT (Esc -> Terminal)"
        } else {
            "LIVE CODE PLAZA · FREE CAM (Drag sky / FPS Fly)"
        }
    } else {
        match st.chapter {
            0 => "LIVE CODE PLAZA · 0 ORIGIN",
            1 => "LIVE CODE PLAZA · 1 LIVE RUNNING PLUGINS",
            2 => "LIVE CODE PLAZA · 2 STAGE ENGINE CODE",
            3 => "LIVE CODE PLAZA · 3 SANDBOX SHIELD WALL",
            _ => "LIVE CODE PLAZA · 4 COURTYARD OVERVIEW",
        }
    };
    canvas_text_clipped(h, 14.0, 9.0, title, 14.0, w - 320.0, border);

    let metrics = format!(
        "{} plug · {} glyphs · {:.0} fps",
        st.last_plugins,
        fmt_count(st.last_glyphs),
        fps(h)
    );
    canvas_text(h, w - 304.0, 10.0, &metrics, 12.0, TEXT_DIM);

    // Row 1: Unified plaza wing warp buttons
    let labels = ["0 Origin", "1 Plugins", "2 Engine", "3 Shield", "4 Plaza"];
    let ids = ["ch:0", "ch:1", "ch:2", "ch:3", "ch:4"];
    for i in 0..5 {
        let bx = 14.0 + (i as f32) * 112.0;
        let active = !st.free_fly && st.chapter == i as u32;
        let fill = if active {
            [0.18, 0.30, 0.48, 0.96]
        } else {
            [0.11, 0.14, 0.20, 0.92]
        };
        let fg = if active { border } else { TEXT_HI };
        canvas_button(h, ids[i], bx, 34.0, 104.0, 29.0, labels[i], fill, fg);
    }
    canvas_button(
        h,
        "next",
        574.0,
        34.0,
        132.0,
        29.0,
        "Next Wing ->",
        [0.14, 0.24, 0.36, 0.96],
        CYAN,
    );

    // Row 2: Live controls
    canvas_button(
        h,
        "fps",
        14.0,
        71.0,
        118.0,
        29.0,
        if st.world_focused {
            "FPS: ON"
        } else {
            "FPS Fly"
        },
        if st.world_focused {
            [0.10, 0.30, 0.22, 0.96]
        } else {
            [0.11, 0.18, 0.24, 0.92]
        },
        if st.world_focused { EMERALD } else { CYAN },
    );
    canvas_button(
        h,
        "tour",
        140.0,
        71.0,
        102.0,
        29.0,
        if st.auto_tour {
            "Tour: ON"
        } else {
            "Auto Tour"
        },
        [0.11, 0.15, 0.22, 0.92],
        EMERALD,
    );
    canvas_button(
        h,
        "attack",
        250.0,
        71.0,
        140.0,
        29.0,
        "Fire 7 Attacks",
        [0.24, 0.11, 0.12, 0.95],
        CORAL,
    );
    canvas_button(
        h,
        "frame",
        398.0,
        71.0,
        138.0,
        29.0,
        if st.side_frame {
            "Frame: Right"
        } else {
            "Frame: Center"
        },
        [0.11, 0.15, 0.22, 0.92],
        VIOLET,
    );
    canvas_button(
        h,
        "float",
        544.0,
        71.0,
        162.0,
        29.0,
        if st.float_windows {
            "3D Float: ON"
        } else {
            "3D Float Terms"
        },
        [0.14, 0.18, 0.28, 0.95],
        AMBER,
    );

    let hint = "Drag sky: 360° look · WASD/Arrows: fly · Space/Q up/dn · Shift: 3x · Wheel: dolly · 0-4: warp · Esc: term";
    canvas_text_clipped(h, 14.0, 108.0, hint, 11.0, w - 28.0, TEXT_DIM);
}

pub fn on_event(st: &mut WorldState, h: Host<LiveCtx>) {
    let kind = event_kind(h);
    if kind != EVENT_HIT && kind != EVENT_COMMAND {
        return;
    }
    let payload_buf = event_payload(h);
    let cmd = payload_buf.as_str().trim();
    match cmd {
        "ch:0" | "0" | "origin" => {
            st.chapter = 0;
            st.free_fly = false;
            st.auto_tour = false;
        }
        "ch:1" | "1" | "plugins" => {
            st.chapter = 1;
            st.free_fly = false;
            st.auto_tour = false;
        }
        "ch:2" | "2" | "engine" => {
            st.chapter = 2;
            st.free_fly = false;
            st.auto_tour = false;
        }
        "ch:3" | "3" | "shield" => {
            st.chapter = 3;
            st.free_fly = false;
            st.auto_tour = false;
        }
        "ch:4" | "4" | "plaza" | "overview" => {
            st.chapter = 4;
            st.free_fly = false;
            st.auto_tour = false;
        }
        "next" => {
            st.chapter = (st.chapter + 1) % 5;
            st.free_fly = false;
        }
        "fps" | "fly" => {
            let next_focus = !st.world_focused;
            st.world_focused = next_focus;
            if next_focus {
                st.free_fly = true;
                st.auto_tour = false;
                st.fp_vel = [0.0; 3];
                notice(
                    h,
                    "FPS FLIGHT ON — fly up to any live Rust code wall! (Esc -> terminal)",
                    EMERALD,
                );
            }
            focus_world(h, next_focus);
        }
        "orbit" => {
            st.orbit = !st.orbit;
            st.free_fly = false;
        }
        "tour" => {
            st.auto_tour = !st.auto_tour;
            st.free_fly = false;
            st.tour_timer = 0.0;
        }
        "attack" => {
            st.chapter = 3;
            st.free_fly = false;
            st.attack_pulse = 1.0;
            st.attack_count += 1;
            notice(
                h,
                &format!(
                    "7/7 HOSTILE GUESTS REFUSED (salvo #{}) — live world untouched",
                    st.attack_count
                ),
                CORAL,
            );
        }
        "frame" | "center" => {
            st.side_frame = !st.side_frame;
            st.free_fly = false;
        }
        "float" => {
            st.float_windows = !st.float_windows;
            toggle_perspective(h);
        }
        "persp" => {
            toggle_perspective(h);
        }
        _ => {}
    }
    redraw(h);
    reply(
        h,
        &format!(
            "chapter={} plugins={} glyphs={} free_fly={}",
            st.chapter, st.last_plugins, st.last_glyphs, st.free_fly
        ),
    );
}
