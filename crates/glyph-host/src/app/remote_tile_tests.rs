//! Deterministic, zero-sleep Stage integration tests for Phase 2c (`Stage DirtyTiles v2` +
//! `data.sock` plumbing):
//! - `M9` final-frame idle strand fix: 4-rect `TileBatch` followed by silence renders all 4 rects
//!   on Tick `N` itself (drained before `upload_provider_pixels`, `BatchAck` sent right after upload).
//! - Retina `2x` (`scale_fp8 = 512`) GPU rendering without top-left quadrant crop + stale
//!   `surface_gen` patch rejection without partial upload triggering `RequestFull`.
//! - Generalized `sync_provider_visibility` & `sync_provider_pace_hz` pausing hidden remote
//!   windows at `0 bps` and tracking output refresh rate (`SetPace`).
//! - `dial_data_socket` in-place `reliable_stream` upgrade preserving pipelined binary packets.

use std::io::{BufRead as _, BufReader, Write as _};
use std::os::unix::fs::PermissionsExt as _;
use std::os::unix::net::{UnixListener, UnixStream};
use std::sync::{mpsc, Arc, Condvar, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use glyph_compose::StageCompositor;
use glyph_port::remote::{encode_deflate, read_packet, write_packet};
use glyph_port::{
    ColorSpace, FrameEncoding, PixelFormat, RemotePacket, SurfaceMeta, SurfaceProvider as _,
    TileBatch, TileRect, DEFAULT_INFLIGHT_WINDOW_DESKTOP, DEFAULT_SCALE_FP8, MAX_RING_DIM,
    REMOTE_PROTOCOL_VERSION,
};
use glyph_wm::{SplitPlacement, SurfaceId, WmAction};

use super::control::tests::{private_dir, test_app_waking};
use super::remote_stream::dial_data_socket;
use super::*;
use crate::providers::RemoteStreamProvider;

#[derive(Default)]
struct WakeSignal {
    n: Mutex<usize>,
    cv: Condvar,
}

impl WakeSignal {
    fn waker(self: &Arc<Self>) -> Arc<dyn Fn() + Send + Sync> {
        let me = Arc::clone(self);
        Arc::new(move || {
            *me.n.lock().expect("wake lock") += 1;
            me.cv.notify_all();
        })
    }

    fn count(&self) -> usize {
        *self.n.lock().expect("wake lock")
    }

    fn wait_since(&self, prev: usize, what: &str) -> usize {
        let deadline = Instant::now() + Duration::from_secs(10);
        let mut n = self.n.lock().expect("wake lock");
        while *n == prev {
            let rem = deadline.saturating_duration_since(Instant::now());
            assert!(!rem.is_zero(), "timed out waiting for {what}");
            n = self.cv.wait_timeout(n, rem).expect("wake cv").0;
        }
        *n
    }
}

fn assert_rgb_close(got: [u8; 4], want: [u8; 3], label: &str) {
    let tol = 12u8;
    assert!(
        got[0].abs_diff(want[0]) <= tol
            && got[1].abs_diff(want[1]) <= tol
            && got[2].abs_diff(want[2]) <= tol,
        "{label}: got {got:?}, want {want:?}"
    );
}

fn attach_remote_unix(
    app: &mut StageApp,
    client_sock: UnixStream,
    label: &str,
    title: &str,
    ws: WorkspaceId,
) -> (WindowId, SurfaceId) {
    let sid = app.alloc_surface_id();
    let tex_id = app.alloc_texture_id();
    let provider = RemoteStreamProvider::from_unix_stream(
        sid,
        tex_id,
        client_sock,
        label.to_owned(),
        Some(title.to_owned()),
        app.make_wake_fn(),
    )
    .expect("from_unix_stream");
    app.register_provider_window_split(
        HostProvider::RemoteStream(Box::new(provider)),
        Some(ws),
        SplitPlacement::Default,
        true,
    )
    .expect("open remote stream window")
}

/// Phase 2c Check (2) — `M9` final-frame idle strand fix:
/// A 4-rect `TileBatch` followed by complete silence MUST upload, send `BatchAck`, commit,
/// damage the output, and render ALL 4 updated rects on **Tick `N`** (zero stranding!).
#[test]
fn m9_four_rect_tile_batch_followed_by_silence_renders_on_same_tick_n() {
    let gpu = glyph_gpu::gpu::test_device::context();
    let dir = private_dir("m9-tile-tick-n");
    let wake = Arc::new(WakeSignal::default());
    let mut app = test_app_waking(&dir.0, wake.waker());
    app.live_config.anim.enabled = false;
    if !app.dock.config().collapsed {
        app.dock.toggle_collapsed();
    }
    if app.dock.config().minimap_visible {
        app.dock.toggle_minimap();
    }

    let compositor = StageCompositor::new(&gpu, wgpu::TextureFormat::Bgra8UnormSrgb);
    app.shared_pipelines = Some(Arc::clone(compositor.shared_pipelines()));
    app.shared_atlas = Some(Arc::clone(compositor.shared_atlas()));
    app.compositor = Some(compositor);

    let out_a = *app.wm.outputs.keys().next().expect("output A");
    let ws_a1 = app.wm.outputs[&out_a].active_workspace;
    app.install_output_hud_layers(out_a);
    app.screens.register_test_output(out_a, (640, 480));
    app.wm.dispatch(WmAction::ResizeOutput {
        output: out_a,
        logical_size: (640.0, 480.0),
        scale_factor: 1.0,
    });
    app.drain_wm_effects();

    let (client_sock, mut server_sock) = UnixStream::pair().expect("pair");
    server_sock
        .set_read_timeout(Some(Duration::from_secs(5)))
        .expect("timeout");
    let (win_id, sid) = attach_remote_unix(&mut app, client_sock, "test:m9", "tiles", ws_a1);
    app.wm.dispatch(WmAction::ToggleFullscreen);
    app.drain_wm_effects();

    let mut clock = Instant::now();
    // Initial tick delivers Connected + Configure + Visibility + SetPace.
    let _ = app.tick_frame_with_gpu(clock, &gpu);
    let (surf_w, surf_h) = match app.providers.get_mut(&sid) {
        Some(HostProvider::RemoteStream(r)) => r.pixels_mut().expect_px(),
        _ => panic!("remote provider"),
    };
    assert!(
        surf_w >= 64 && surf_h >= 64,
        "window sized: {surf_w}x{surf_h}"
    );

    // 1. Send initial solid-black FULL_FRAME (batch_seq = 1).
    let w0 = wake.count();
    write_packet(
        &mut server_sock,
        &RemotePacket::TileBatch(TileBatch {
            batch_seq: 1,
            surface_gen: 1,
            ack_configure: 0,
            surface_w: surf_w as u16,
            surface_h: surf_h as u16,
            scale_fp8: DEFAULT_SCALE_FP8,
            format: PixelFormat::Bgra8,
            color_space: ColorSpace::Srgb,
            full_frame: true,
            premultiplied: false,
            rects: vec![TileRect {
                x: 0,
                y: 0,
                w: surf_w as u16,
                h: surf_h as u16,
                codec: FrameEncoding::Raw,
                solid_fill: true,
                payload: vec![0, 0, 0, 255],
            }],
        }),
    )
    .expect("write init black");
    wake.wait_since(w0, "batch 1 decoded");
    clock += Duration::from_millis(16);
    let _ = app.tick_frame_with_gpu(clock, &gpu);

    // Wait for BatchAck(seq=1) on server side to confirm batch 1 uploaded.
    loop {
        if matches!(
            read_packet(&mut server_sock).expect("read batch ack 1"),
            RemotePacket::BatchAck {
                last_batch_seq: 1,
                ..
            }
        ) {
            break;
        }
    }
    // Clear redraw flag before testing Tick N!
    app.screens.clear_redraw(out_a);

    // 2. Send a 4-rect TileBatch (red TL, green TR, blue BL, yellow BR) followed by SILENCE.
    let hw = (surf_w / 2) as u16;
    let hh = (surf_h / 2) as u16;
    let w1 = wake.count();
    let yellow_px = [0u8, 255, 255, 255].repeat(usize::from(hw) * usize::from(hh));
    write_packet(
        &mut server_sock,
        &RemotePacket::TileBatch(TileBatch {
            batch_seq: 2,
            surface_gen: 1,
            ack_configure: 0,
            surface_w: surf_w as u16,
            surface_h: surf_h as u16,
            scale_fp8: DEFAULT_SCALE_FP8,
            format: PixelFormat::Bgra8,
            color_space: ColorSpace::Srgb,
            full_frame: false,
            premultiplied: false,
            rects: vec![
                TileRect {
                    x: 0,
                    y: 0,
                    w: hw,
                    h: hh,
                    codec: FrameEncoding::Raw,
                    solid_fill: true,
                    payload: vec![0, 0, 255, 255], // red (BGRA)
                },
                TileRect {
                    x: hw,
                    y: 0,
                    w: hw,
                    h: hh,
                    codec: FrameEncoding::Raw,
                    solid_fill: true,
                    payload: vec![0, 255, 0, 255], // green
                },
                TileRect {
                    x: 0,
                    y: hh,
                    w: hw,
                    h: hh,
                    codec: FrameEncoding::Raw,
                    solid_fill: true,
                    payload: vec![255, 0, 0, 255], // blue
                },
                TileRect {
                    x: hw,
                    y: hh,
                    w: hw,
                    h: hh,
                    codec: FrameEncoding::Deflate,
                    solid_fill: false,
                    payload: encode_deflate(&yellow_px).expect("deflate yellow"),
                },
            ],
        }),
    )
    .expect("write 4-rect patch");
    // Wait on the condvar wake for the background reader to decode batch 2 (zero sleeps!).
    wake.wait_since(w1, "4-rect batch 2 decoded");

    // Execute ONE SINGLE Tick N (followed by complete silence from server!).
    clock += Duration::from_millis(16);
    let _ = app.tick_frame_with_gpu(clock, &gpu);

    // M9 invariant: pending_batches is ALREADY drained & uploaded on Tick N (NOT stranded!),
    // BatchAck(seq=2) is ALREADY sent, and output is marked dirty on Tick N!
    let pending = match app.providers.get(&sid) {
        Some(HostProvider::RemoteStream(r)) => r.pending_batch_count(),
        _ => panic!("remote provider"),
    };
    assert_eq!(
        pending, 0,
        "M9: final batch must NOT strand in pending queue"
    );
    assert!(
        app.screens.needs_redraw(out_a),
        "M9: Tick N must schedule redraw immediately after upload + commit"
    );
    loop {
        if matches!(
            read_packet(&mut server_sock).expect("read batch ack 2"),
            RemotePacket::BatchAck {
                last_batch_seq: 2,
                ..
            }
        ) {
            break;
        }
    }

    // Render on Tick N and inspect the actual GPU pixels of all 4 quadrants!
    let shot_path = dir.0.join("tick-n.png");
    app.capture_output_png_with_gpu(&gpu, Some(out_a), shot_path.to_str().unwrap())
        .expect("capture on Tick N");
    let img = image::open(&shot_path).expect("decode png").to_rgba8();
    let (iw, ih) = img.dimensions();
    assert_eq!((iw, ih), (640, 480));
    let px = |x: u32, y: u32| -> [u8; 4] { img.get_pixel(x, y).0 };
    assert_rgb_close(px(iw / 4, ih / 4), [255, 0, 0], "Tick N top-left red");
    assert_rgb_close(
        px(iw * 3 / 4, ih / 4),
        [0, 255, 0],
        "Tick N top-right green",
    );
    assert_rgb_close(
        px(iw / 4, ih * 3 / 4),
        [0, 0, 255],
        "Tick N bottom-left blue",
    );
    assert_rgb_close(
        px(iw * 3 / 4, ih * 3 / 4),
        [255, 255, 0],
        "Tick N bottom-right yellow",
    );

    // Clean close.
    let _ = win_id;
    app.wm.dispatch(WmAction::CloseFocused);
    app.drain_wm_effects();
}

/// Phase 2c Check (3) — GPU end-to-end Retina `2x` (`scale_fp8 = 512`) + stale `surface_gen`:
/// Verifies a `2x` physical buffer (`1280x960`, `scale_fp8 = 512`) inside a `640x480` logical
/// window displays ALL 4 quadrants (never cropping to top-left 25%), and a stale `surface_gen = 1`
/// patch after `surface_gen = 2` triggers `RequestFull` without corrupting any pixel.
#[test]
fn retina_2x_scale_fp8_renders_full_buffer_and_rejects_stale_surface_gen() {
    let gpu = glyph_gpu::gpu::test_device::context();
    let dir = private_dir("retina-2x-gen");
    let wake = Arc::new(WakeSignal::default());
    let mut app = test_app_waking(&dir.0, wake.waker());
    app.live_config.anim.enabled = false;
    if !app.dock.config().collapsed {
        app.dock.toggle_collapsed();
    }
    if app.dock.config().minimap_visible {
        app.dock.toggle_minimap();
    }

    let compositor = StageCompositor::new(&gpu, wgpu::TextureFormat::Bgra8UnormSrgb);
    app.shared_pipelines = Some(Arc::clone(compositor.shared_pipelines()));
    app.shared_atlas = Some(Arc::clone(compositor.shared_atlas()));
    app.compositor = Some(compositor);

    let out_a = *app.wm.outputs.keys().next().expect("output A");
    let ws_a1 = app.wm.outputs[&out_a].active_workspace;
    app.install_output_hud_layers(out_a);
    app.screens.register_test_output(out_a, (640, 480));
    app.wm.dispatch(WmAction::ResizeOutput {
        output: out_a,
        logical_size: (640.0, 480.0),
        scale_factor: 1.0,
    });
    app.drain_wm_effects();

    let (client_sock, mut server_sock) = UnixStream::pair().expect("pair");
    server_sock
        .set_read_timeout(Some(Duration::from_secs(5)))
        .expect("timeout");
    let (_, sid) = attach_remote_unix(&mut app, client_sock, "test:retina", "retina", ws_a1);
    app.wm.dispatch(WmAction::ToggleFullscreen);
    app.drain_wm_effects();

    let mut clock = Instant::now();
    let _ = app.tick_frame_with_gpu(clock, &gpu);
    let (logical_w, logical_h) = match app.providers.get_mut(&sid) {
        Some(HostProvider::RemoteStream(r)) => r.pixels_mut().expect_px(),
        _ => panic!("remote provider"),
    };
    let phys_w = (logical_w * 2) as u16;
    let phys_h = (logical_h * 2) as u16;

    // 1. Send 2x Retina FULL_FRAME (surface_gen = 2, scale_fp8 = 512) with 4 distinct quadrants:
    //    If expect_px were NOT scaled by 2x, stage_quad.wgsl would crop to top-left red only!
    let w0 = wake.count();
    write_packet(
        &mut server_sock,
        &RemotePacket::TileBatch(TileBatch {
            batch_seq: 1,
            surface_gen: 2,
            ack_configure: 0,
            surface_w: phys_w,
            surface_h: phys_h,
            scale_fp8: 512,
            format: PixelFormat::Bgra8,
            color_space: ColorSpace::Srgb,
            full_frame: true,
            premultiplied: false,
            rects: vec![
                TileRect {
                    x: 0,
                    y: 0,
                    w: phys_w / 2,
                    h: phys_h / 2,
                    codec: FrameEncoding::Raw,
                    solid_fill: true,
                    payload: vec![0, 0, 255, 255], // red TL
                },
                TileRect {
                    x: phys_w / 2,
                    y: 0,
                    w: phys_w / 2,
                    h: phys_h / 2,
                    codec: FrameEncoding::Raw,
                    solid_fill: true,
                    payload: vec![0, 255, 0, 255], // green TR
                },
                TileRect {
                    x: 0,
                    y: phys_h / 2,
                    w: phys_w / 2,
                    h: phys_h / 2,
                    codec: FrameEncoding::Raw,
                    solid_fill: true,
                    payload: vec![255, 0, 0, 255], // blue BL
                },
                TileRect {
                    x: phys_w / 2,
                    y: phys_h / 2,
                    w: phys_w / 2,
                    h: phys_h / 2,
                    codec: FrameEncoding::Raw,
                    solid_fill: true,
                    payload: vec![0, 255, 255, 255], // yellow BR
                },
            ],
        }),
    )
    .expect("write 2x full");
    wake.wait_since(w0, "2x batch decoded");
    clock += Duration::from_millis(16);
    let _ = app.tick_frame_with_gpu(clock, &gpu);

    let desc = app.providers[&sid]
        .as_provider()
        .external_texture()
        .expect("external_texture");
    assert_eq!(desc.expect_px, (u32::from(phys_w), u32::from(phys_h)));

    let shot_2x = dir.0.join("retina-2x.png");
    app.capture_output_png_with_gpu(&gpu, Some(out_a), shot_2x.to_str().unwrap())
        .expect("capture 2x");
    let img = image::open(&shot_2x).expect("png").to_rgba8();
    let (iw, ih) = img.dimensions();
    assert_rgb_close(img.get_pixel(iw / 4, ih / 4).0, [255, 0, 0], "2x TL red");
    assert_rgb_close(
        img.get_pixel(iw * 3 / 4, ih * 3 / 4).0,
        [255, 255, 0],
        "2x BR yellow must be visible (not cropped to top-left red!)",
    );

    // 2. Send a stale surface_gen = 1 patch painting TL white; must be rejected without upload
    //    and trigger RequestFull.
    let w1 = wake.count();
    write_packet(
        &mut server_sock,
        &RemotePacket::TileBatch(TileBatch {
            batch_seq: 2,
            surface_gen: 1,
            ack_configure: 0,
            surface_w: phys_w,
            surface_h: phys_h,
            scale_fp8: 512,
            format: PixelFormat::Bgra8,
            color_space: ColorSpace::Srgb,
            full_frame: false,
            premultiplied: false,
            rects: vec![TileRect {
                x: 0,
                y: 0,
                w: phys_w / 2,
                h: phys_h / 2,
                codec: FrameEncoding::Raw,
                solid_fill: true,
                payload: vec![255, 255, 255, 255],
            }],
        }),
    )
    .expect("write stale gen 1");
    wake.wait_since(w1, "stale gen 1 decoded");
    clock += Duration::from_millis(16);
    let _ = app.tick_frame_with_gpu(clock, &gpu);

    // Server must receive RequestFull mentioning surface_gen.
    let mut saw_request_full = false;
    for _ in 0..8 {
        match read_packet(&mut server_sock).expect("read request_full") {
            RemotePacket::RequestFull { reason } if reason.contains("surface_gen") => {
                saw_request_full = true;
                break;
            }
            _ => {}
        }
    }
    assert!(saw_request_full, "stale surface_gen must send RequestFull");

    // Top-left pixel MUST remain red (zero partial upload!).
    let shot_after = dir.0.join("retina-after-stale.png");
    app.capture_output_png_with_gpu(&gpu, Some(out_a), shot_after.to_str().unwrap())
        .expect("capture after stale");
    let img_after = image::open(&shot_after).expect("png").to_rgba8();
    assert_rgb_close(
        img_after.get_pixel(iw / 4, ih / 4).0,
        [255, 0, 0],
        "rejected stale patch must leave top-left red untouched",
    );
}

/// Generalized `sync_provider_visibility` & `sync_provider_pace_hz` for `RemoteStreamProvider`:
/// hidden workspace and occluded output pause the remote sender (`Visibility(false)` -> `0 bps`),
/// reveal resumes it (`Visibility(true)`), and output refresh changes forward `SetPace(hz)`.
#[test]
fn sync_provider_visibility_and_pace_hz_control_remote_stream() {
    let dir = private_dir("remote-vis-pace");
    let wake = Arc::new(WakeSignal::default());
    let mut app = test_app_waking(&dir.0, wake.waker());
    app.live_config.anim.enabled = false;

    let out_a = *app.wm.outputs.keys().next().expect("output A");
    let ws_a1 = app.wm.outputs[&out_a].active_workspace;
    let ws_a2 = app
        .wm
        .create_workspace(out_a, "ws-a2")
        .expect("hidden workspace A2");
    app.install_output_hud_layers(out_a);
    app.screens.register_test_output(out_a, (800, 600));

    let (client_sock, mut server_sock) = UnixStream::pair().expect("pair");
    server_sock
        .set_read_timeout(Some(Duration::from_secs(5)))
        .expect("timeout");
    let (_, _sid) = attach_remote_unix(&mut app, client_sock, "test:vis", "vis", ws_a1);

    let mut clock = Instant::now();
    // Helper: push a Ping barrier so every previously queued control packet flushes before Pong.
    let mut next_nonce = 1u64;
    let mut drain_until_pong = |server: &mut UnixStream| -> Vec<RemotePacket> {
        let nonce = next_nonce;
        next_nonce += 1;
        write_packet(server, &RemotePacket::Ping { nonce }).expect("write ping");
        let mut out = Vec::new();
        loop {
            let pkt = read_packet(server).expect("read packet before pong");
            if matches!(pkt, RemotePacket::Pong { nonce: n } if n == nonce) {
                break;
            }
            out.push(pkt);
        }
        out
    };

    // 1. Initial tick: Connected + Visibility(true) + SetPace(60).
    let _ = app.tick_frame(clock);
    let init_pkts = drain_until_pong(&mut server_sock);
    assert!(
        init_pkts.contains(&RemotePacket::Visibility { visible: true }),
        "initial tick must send Visibility(true): {init_pkts:?}"
    );
    assert!(
        init_pkts.contains(&RemotePacket::SetPace { hz: 60 }),
        "initial tick must send SetPace(60): {init_pkts:?}"
    );

    // 2. Switch to hidden workspace ws_a2 -> Visibility(false) once; 3 repeated ticks emit 0 dups.
    app.wm.dispatch(WmAction::SwitchWorkspace(ws_a2));
    app.drain_wm_effects();
    for _ in 0..3 {
        clock += Duration::from_millis(16);
        let _ = app.tick_frame(clock);
    }
    let hide_vis: Vec<bool> = drain_until_pong(&mut server_sock)
        .into_iter()
        .filter_map(|p| match p {
            RemotePacket::Visibility { visible } => Some(visible),
            _ => None,
        })
        .collect();
    assert_eq!(
        hide_vis,
        vec![false],
        "workspace hide + 3 idempotent ticks must send exactly one Visibility(false)"
    );

    // 3. Switch back to ws_a1 -> Visibility(true).
    app.wm.dispatch(WmAction::SwitchWorkspace(ws_a1));
    app.drain_wm_effects();
    let show_vis: Vec<bool> = drain_until_pong(&mut server_sock)
        .into_iter()
        .filter_map(|p| match p {
            RemotePacket::Visibility { visible } => Some(visible),
            _ => None,
        })
        .collect();
    assert_eq!(
        show_vis,
        vec![true],
        "workspace reveal must send Visibility(true)"
    );

    // 4. Occlude output -> Visibility(false); un-occlude -> Visibility(true).
    app.on_output_occluded(out_a, true);
    app.on_output_occluded(out_a, false);
    // 5. Change output refresh interval to 120 Hz -> SetPace(120).
    let _ = app.handle_output_vsync_at(out_a, 1.0, 1.0 / 120.0, clock);
    let tail_pkts = drain_until_pong(&mut server_sock);
    let occ_vis: Vec<bool> = tail_pkts
        .iter()
        .filter_map(|p| match p {
            RemotePacket::Visibility { visible } => Some(*visible),
            _ => None,
        })
        .collect();
    let tail_pace: Vec<u16> = tail_pkts
        .iter()
        .filter_map(|p| match p {
            RemotePacket::SetPace { hz } => Some(*hz),
            _ => None,
        })
        .collect();
    assert_eq!(
        occ_vis,
        vec![false, true],
        "occlude + unocclude must send Visibility(false) then Visibility(true)"
    );
    assert_eq!(
        tail_pace,
        vec![120],
        "120 Hz output refresh update must send SetPace(120)"
    );

    // Clean close.
    app.wm.dispatch(WmAction::CloseFocused);
    app.drain_wm_effects();
}

/// `dial_data_socket` in-place `reliable_stream` upgrade: verifies JSON open handshake,
/// zero over-read across the `\n` boundary when the server immediately pipelines `Hello` +
/// `TileBatch`, and clean handoff into `RemoteStreamProvider::from_unix_stream`.
#[test]
fn dial_data_socket_in_place_upgrade_preserves_pipelined_tile_batch() {
    let dir = private_dir("data-sock-upgrade");
    std::fs::set_permissions(&dir.0, std::fs::Permissions::from_mode(0o700)).expect("0700");
    let sock_path = dir.0.join("data.sock");
    let listener = UnixListener::bind(&sock_path).expect("bind data.sock");
    std::fs::set_permissions(&sock_path, std::fs::Permissions::from_mode(0o600)).expect("0600");

    let server = thread::spawn(move || {
        let (mut conn, _) = listener.accept().expect("accept");
        let mut reader = BufReader::new(conn.try_clone().expect("clone"));
        let mut open_line = String::new();
        reader.read_line(&mut open_line).expect("read open");
        let req: serde_json::Value = serde_json::from_str(&open_line).expect("json");
        assert_eq!(req["op"], "open");
        assert_eq!(req["host"], "node-2");
        assert_eq!(req["capability"], "stage.tiles/v1");
        assert_eq!(req["mode"], "reliable_stream");
        assert_eq!(req["framing"], "raw");

        // Write `{"ok":true}\n` AND immediately pipeline v2 Hello + TileBatch on the same FD!
        conn.write_all(b"{\"ok\":true}\n").expect("write ok");
        write_packet(
            &mut conn,
            &RemotePacket::Hello {
                version: REMOTE_PROTOCOL_VERSION,
                meta: SurfaceMeta {
                    title: "Pipelined Remote".to_owned(),
                    ..SurfaceMeta::default()
                },
                inflight_window: DEFAULT_INFLIGHT_WINDOW_DESKTOP,
                max_dim: MAX_RING_DIM,
            },
        )
        .expect("write hello");
        write_packet(
            &mut conn,
            &RemotePacket::TileBatch(TileBatch {
                batch_seq: 1,
                surface_gen: 1,
                ack_configure: 0,
                surface_w: 4,
                surface_h: 4,
                scale_fp8: DEFAULT_SCALE_FP8,
                format: PixelFormat::Rgba8,
                color_space: ColorSpace::Srgb,
                full_frame: true,
                premultiplied: false,
                rects: vec![TileRect {
                    x: 0,
                    y: 0,
                    w: 4,
                    h: 4,
                    codec: FrameEncoding::Raw,
                    solid_fill: true,
                    payload: vec![12, 34, 56, 255],
                }],
            }),
        )
        .expect("write batch");
        write_packet(&mut conn, &RemotePacket::Close).expect("write close");
    });

    let stream = dial_data_socket(&sock_path, "node-2", "stage.tiles/v1").expect("dial data.sock");
    let (wake_tx, wake_rx) = mpsc::channel::<()>();
    let wake_tx = Mutex::new(wake_tx);
    let wake: Arc<dyn Fn() + Send + Sync> = Arc::new(move || {
        let _ = wake_tx.lock().expect("wake").send(());
    });
    let mut provider = RemoteStreamProvider::from_unix_stream(
        SurfaceId(99),
        990,
        stream,
        "data.sock:node-2/stage.tiles/v1".to_owned(),
        None,
        wake,
    )
    .expect("from_unix_stream");

    let mut uploaded = Vec::new();
    let mut saw_title = false;
    while uploaded.is_empty() || !saw_title {
        wake_rx
            .recv_timeout(Duration::from_secs(5))
            .expect("wake pipelined");
        provider.drain_client_events();
        provider.upload_batches_with(&mut |_, b| {
            uploaded.push(b.clone());
            true
        });
        for msg in provider.poll(0.0) {
            if matches!(msg, SurfaceMessage::UpdateMeta { title: Some(ref t), .. } if t == "Pipelined Remote")
            {
                saw_title = true;
            }
        }
    }
    assert_eq!(uploaded.len(), 1);
    assert_eq!(uploaded[0].rects[0].data, [12, 34, 56, 255].repeat(16));
    server.join().expect("server join");
}

/// `I5` total-deadline regression test: a peer that dribbles 1 byte every 80 ms without `\n`
/// MUST fail within the single total deadline (`200 ms`), never resetting a per-byte timer!
#[test]
fn dial_data_socket_enforces_total_deadline_against_byte_dribbling_peer() {
    use super::remote_stream::dial_data_socket_with_timeout;

    let dir = private_dir("data-sock-dribble");
    std::fs::set_permissions(&dir.0, std::fs::Permissions::from_mode(0o700)).expect("0700");
    let sock_path = dir.0.join("data.sock");
    let listener = UnixListener::bind(&sock_path).expect("bind");
    std::fs::set_permissions(&sock_path, std::fs::Permissions::from_mode(0o600)).expect("0600");

    let (stop_tx, stop_rx) = mpsc::channel::<()>();
    let srv = thread::spawn(move || {
        let (mut conn, _) = listener.accept().expect("accept");
        let mut reader = BufReader::new(conn.try_clone().expect("clone"));
        let mut line = String::new();
        let _ = reader.read_line(&mut line);
        // Dribble 1 byte every 80 ms: per-byte timeout would wait 10+ seconds, total 200 ms cap
        // must abort after ~200 ms!
        for _ in 0..40 {
            if conn.write_all(b"{").is_err() {
                break;
            }
            if stop_rx.recv_timeout(Duration::from_millis(80)).is_ok() {
                break;
            }
        }
    });

    let t0 = Instant::now();
    let err = dial_data_socket_with_timeout(
        &sock_path,
        "node-1",
        "stage.tiles/v1",
        Duration::from_millis(200),
    )
    .expect_err("dribbling peer must time out under total deadline");
    let elapsed = t0.elapsed();
    let _ = stop_tx.send(());
    let _ = srv.join();
    assert!(
        elapsed < Duration::from_millis(900),
        "total deadline must cap dribbling peer (~200 ms), took {elapsed:?} (err: {err})"
    );
}
