//! Standalone animated SHM `FrameRing` surface producer example.
//!
//! Usage:
//!   cargo run -p glyph-port --example stage_plasma_producer -- /tmp/glyph-stage-surface.sock
//!   GLYPH_STAGE_SURFACE_SOCKET=/tmp/glyph-stage-surface.sock cargo run -p glyph-port --example stage_plasma_producer

use std::env;
use std::process::ExitCode;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread;
use std::time::{Duration, Instant};

use glyph_port::frame_ring::{SurfacePortClient, SurfacePortResponse, MAX_RING_DIM};
use glyph_port::{ContentKind, PixelFormat, SurfaceInput, SurfaceMeta};

const INITIAL_WIDTH: u32 = 640;
const INITIAL_HEIGHT: u32 = 400;
const MIN_DIM: u32 = 64;
const FRAME_INTERVAL: Duration = Duration::from_micros(16_667);

static RUNNING: AtomicBool = AtomicBool::new(true);

#[cfg(unix)]
fn install_signal_handlers() {
    const SIGINT: i32 = 2;
    const SIGTERM: i32 = 15;

    extern "C" {
        fn signal(sig: i32, handler: extern "C" fn(i32)) -> usize;
    }

    extern "C" fn on_signal(_sig: i32) {
        RUNNING.store(false, Ordering::SeqCst);
    }

    // SAFETY: `on_signal` performs only a lock-free `AtomicBool::store`, which is
    // async-signal-safe. `SIGINT` (2) and `SIGTERM` (15) are standard POSIX signal numbers.
    unsafe {
        let _ = signal(SIGINT, on_signal);
        let _ = signal(SIGTERM, on_signal);
    }
}

#[cfg(not(unix))]
fn install_signal_handlers() {}

struct CursorState {
    x: f32,
    y: f32,
    active: bool,
    energy: f32,
    pulse_phase: f32,
}

impl Default for CursorState {
    fn default() -> Self {
        Self {
            x: (INITIAL_WIDTH as f32) * 0.5,
            y: (INITIAL_HEIGHT as f32) * 0.5,
            active: false,
            energy: 0.0,
            pulse_phase: 0.0,
        }
    }
}

fn render_plasma_frame(
    pixels: &mut [u8],
    width: u32,
    height: u32,
    t: f32,
    cursor: &CursorState,
    focused: bool,
) {
    let w = width as usize;
    let h = height as usize;
    let inv_w = 1.0 / (width.max(1) as f32);
    let inv_h = 1.0 / (height.max(1) as f32);

    // Precompute per-column and per-row wave components for crisp 60 FPS even in debug builds.
    let mut sin_x = vec![0.0f32; w];
    let mut cos_x = vec![0.0f32; w];
    for (x, (sx, cx)) in sin_x.iter_mut().zip(cos_x.iter_mut()).enumerate() {
        let nx = (x as f32) * inv_w;
        *sx = (nx * 9.0 + t * 1.4).sin();
        *cx = (nx * 5.0 - t * 0.9).cos();
    }

    let mut sin_y = vec![0.0f32; h];
    let mut cos_y = vec![0.0f32; h];
    for (y, (sy, cy)) in sin_y.iter_mut().zip(cos_y.iter_mut()).enumerate() {
        let ny = (y as f32) * inv_h;
        *sy = (ny * 7.5 - t * 1.1).sin();
        *cy = (ny * 4.5 + t * 0.7).cos();
    }

    let grid_step = 32usize;
    let ripple_active = cursor.energy > 0.01;
    let ripple_radius_sq = (width.min(height) as f32 * 0.45).powi(2).max(1.0);

    for y in 0..h {
        let sy = sin_y[y];
        let cy = cos_y[y];
        let dy = (y as f32) - cursor.y;
        let dy_sq = dy * dy;
        let on_grid_y = y % grid_step == 0;
        let on_border_y = y < 2 || y + 2 >= h;
        let row_offset = y * w * 4;

        for x in 0..w {
            let sx = sin_x[x];
            let cx = cos_x[x];

            // Layered interference plasma field.
            let mut field = (sx + sy + (sx * cy + cx * sy) * 0.75) * 0.35;

            // Interactive cursor ripple ring + glow.
            let mut cursor_glow = 0.0f32;
            if ripple_active {
                let dx = (x as f32) - cursor.x;
                let dist_sq = dx * dx + dy_sq;
                if dist_sq < ripple_radius_sq {
                    let dist = dist_sq.sqrt();
                    let falloff = (1.0 - dist_sq / ripple_radius_sq).max(0.0);
                    let wave = (dist * 0.14 - t * 8.5 - cursor.pulse_phase).sin();
                    field += wave * falloff * cursor.energy * 0.85;
                    if dist < 24.0 {
                        cursor_glow = (1.0 - dist / 24.0) * cursor.energy;
                    }
                }
            }

            // Map field to deep cyan / violet / magenta palette.
            let phase = field * std::f32::consts::PI;
            let mut r = (phase + 0.2).sin() * 0.42 + 0.48;
            let mut g = (phase + 2.1).sin() * 0.36 + 0.42;
            let mut b = (phase + 4.0).sin() * 0.44 + 0.56;

            // Crisp architectural coordinate grid overlay.
            if on_grid_y || x % grid_step == 0 {
                let major = (y % (grid_step * 4) == 0) || (x % (grid_step * 4) == 0);
                let boost = if major { 0.20 } else { 0.09 };
                r = (r + boost).min(1.0);
                g = (g + boost * 1.1).min(1.0);
                b = (b + boost * 1.3).min(1.0);
            }

            // Bright interactive cursor spotlight.
            if cursor_glow > 0.0 {
                r = (r + cursor_glow * 0.7).min(1.0);
                g = (g + cursor_glow * 0.85).min(1.0);
                b = (b + cursor_glow * 1.0).min(1.0);
            }

            // Subtle border indicating focus state.
            if on_border_y || x < 2 || x + 2 >= w {
                if focused {
                    r = 0.35;
                    g = 0.85;
                    b = 1.0;
                } else {
                    r *= 0.65;
                    g *= 0.65;
                    b *= 0.75;
                }
            }

            let idx = row_offset + x * 4;
            pixels[idx] = (r.clamp(0.0, 1.0) * 255.0) as u8;
            pixels[idx + 1] = (g.clamp(0.0, 1.0) * 255.0) as u8;
            pixels[idx + 2] = (b.clamp(0.0, 1.0) * 255.0) as u8;
            pixels[idx + 3] = 255;
        }
    }
}

fn resolve_socket_path() -> Result<String, String> {
    if let Some(arg) = env::args().nth(1) {
        if !arg.is_empty() {
            return Ok(arg);
        }
    }
    if let Ok(env_path) = env::var("GLYPH_STAGE_SURFACE_SOCKET") {
        if !env_path.is_empty() {
            return Ok(env_path);
        }
    }
    Err(
        "missing SurfacePort socket path: pass as argv[1] or set GLYPH_STAGE_SURFACE_SOCKET"
            .to_owned(),
    )
}

fn main() -> ExitCode {
    install_signal_handlers();

    let socket_path = match resolve_socket_path() {
        Ok(p) => p,
        Err(err) => {
            eprintln!("stage_plasma_producer: {err}");
            return ExitCode::FAILURE;
        }
    };

    let meta = SurfaceMeta {
        title: "Plasma (SHM FrameRing)".to_owned(),
        app_id: "glyph.example.plasma".to_owned(),
        kind: ContentKind::ExternalTexture,
        takes_key_focus: true,
        ..SurfaceMeta::default()
    };

    let mut client = match SurfacePortClient::connect(
        &socket_path,
        meta,
        INITIAL_WIDTH,
        INITIAL_HEIGHT,
        PixelFormat::Rgba8,
        false,
    ) {
        Ok(c) => c,
        Err(err) => {
            eprintln!("stage_plasma_producer: failed to connect to {socket_path}: {err}");
            return ExitCode::FAILURE;
        }
    };

    let mut width = INITIAL_WIDTH;
    let mut height = INITIAL_HEIGHT;
    let mut pixels = vec![0u8; (width as usize) * (height as usize) * 4];
    let mut cursor = CursorState::default();
    let mut focused = true;
    let mut pending_ack: Option<u64> = None;

    let start = Instant::now();
    while RUNNING.load(Ordering::Acquire) {
        let frame_start = Instant::now();

        for resp in client.poll_responses() {
            match resp {
                SurfacePortResponse::Configure { configure, .. } => {
                    let target_w = (configure.width.round() as u32).clamp(MIN_DIM, MAX_RING_DIM);
                    let target_h = (configure.height.round() as u32).clamp(MIN_DIM, MAX_RING_DIM);
                    pending_ack = Some(configure.serial.0);
                    if target_w != width || target_h != height {
                        if let Err(err) = client.resize(target_w, target_h) {
                            eprintln!("stage_plasma_producer: resize failed: {err}");
                        } else {
                            width = target_w;
                            height = target_h;
                            pixels.resize((width as usize) * (height as usize) * 4, 0);
                        }
                    }
                }
                SurfacePortResponse::Focus { focused: f } => {
                    focused = f;
                }
                SurfacePortResponse::Input { event } => match event {
                    SurfaceInput::PointerMotion { x, y, .. } => {
                        cursor.x = x;
                        cursor.y = y;
                        cursor.active = true;
                        cursor.energy = cursor.energy.max(0.85);
                    }
                    SurfaceInput::PointerButton {
                        pressed: true,
                        x,
                        y,
                        ..
                    } => {
                        cursor.x = x;
                        cursor.y = y;
                        cursor.active = true;
                        cursor.energy = 1.5;
                        cursor.pulse_phase += 1.25;
                    }
                    SurfaceInput::PointerLeave => {
                        cursor.active = false;
                    }
                    _ => {}
                },
                SurfacePortResponse::CloseRequested => {
                    RUNNING.store(false, Ordering::Release);
                    break;
                }
                SurfacePortResponse::Error { message } => {
                    eprintln!("stage_plasma_producer: compositor error: {message}");
                }
                SurfacePortResponse::Welcome { .. }
                | SurfacePortResponse::Visibility { .. }
                | SurfacePortResponse::GpuFrameReleased { .. }
                | SurfacePortResponse::FramePresented { .. }
                | SurfacePortResponse::DismissOverlays => {}
            }
        }

        if !RUNNING.load(Ordering::Acquire) || client.is_disconnected() {
            break;
        }

        let t = start.elapsed().as_secs_f32();
        if !cursor.active {
            cursor.energy = (cursor.energy * 0.94).max(0.0);
        } else {
            cursor.energy = (cursor.energy * 0.985).max(0.55);
        }

        render_plasma_frame(&mut pixels, width, height, t, &cursor, focused);
        if let Err(err) = client.publish_frame(&pixels, pending_ack.take()) {
            eprintln!("stage_plasma_producer: publish_frame stopped: {err}");
            break;
        }

        let elapsed = frame_start.elapsed();
        if let Some(remaining) = FRAME_INTERVAL.checked_sub(elapsed) {
            thread::sleep(remaining);
        }
    }

    ExitCode::SUCCESS
}
