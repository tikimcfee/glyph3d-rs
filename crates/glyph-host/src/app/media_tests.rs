//! Deterministic, zero-sleep Phase 3a + 3b verification tests in `glyph-host`:
//! - `dial_data_socket_split` cross-platform `SCM_RIGHTS` split `(ctrl_fd, data_fd)` handshake.
//! - `MediaEncoder` / `MediaDecoder` trait swappability (`RawBgraCodec` <-> `CustomFleetCodec(128)`),
//!   per-GOP wire roundtrip, `GOP #14` `STALLED_50MS` proactive shed -> `ERR_STALE_GOP` reset ->
//!   `GOP #15 IDR` recovery, deterministic rate-limited `Pli` (`>= max(250 ms, 2 * srtt)`), and
//!   `Visibility(false)` -> 0 frames encoded / 0 wire bytes.
//! - End-to-end `RemoteMediaProvider` over split `(ctrl_fd, data_fd)` rendering custom codec
//!   (`codec_id = 128`) BGRA AND 2-plane NV12 (`stage_quad_nv12.wgsl`) frames inside `StageApp` on
//!   Tick `N` (preserving `M9` zero-strand ordering).
//! - Generalized GPU fence retirement inside `StageApp` proving a leased GPU surface pool slot
//!   is NOT returned to its pool until `queue.on_submitted_work_done` completes and flushes.

use std::io::{BufRead as _, BufReader};
use std::os::unix::fs::PermissionsExt as _;
use std::os::unix::net::{UnixListener, UnixStream};
use std::sync::{Arc, Condvar, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use agent_dp_wire::{
    write_data_frame, DataFrame, PathTelemetry, ResetDirection, TELEMETRY_FLAG_STALLED_50MS,
};
use glyph_compose::StageCompositor;
use glyph_port::SurfaceProvider as _;
use glyph_wm::{SplitPlacement, WmAction};
use local_sock::send_split_pair;

use super::control::tests::{private_dir, test_app_waking};
use super::remote_stream::dial_data_socket_split;
use super::*;
use crate::media::{
    parse_gop_stream_new, write_ctrl_msg, CodecId, CustomFleetCodec, DecodedSurface, GpuFenceToken,
    MediaColorInfo, MediaDecoder, MediaEncoder, MediaEncoderConfig, MediaFrameInput,
    MediaGopReceiver, MediaGopSender, PairedControlMsg, PliRateLimiter, RawBgraCodec,
    RemoteMediaProvider, SurfaceSlotPool, CUSTOM_FLEET_DEMO_CODEC_ID, ERR_STALE_GOP,
};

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

fn solid_bgra(w: u16, h: u16, bgra: [u8; 4], pts_us: u64) -> MediaFrameInput {
    MediaFrameInput::BgraCpu {
        width: w,
        height: h,
        stride: u32::from(w) * 4,
        pts_us,
        data: bgra.repeat(usize::from(w) * usize::from(h)),
    }
}

/// Verifies `MediaEncoder` / `MediaDecoder` trait swappability across `RawBgraCodec` (codec 0)
/// and `CustomFleetCodec` (`codec_id = 128`), proving zero wire-layer or receiver-layer changes
/// are needed to swap codecs.
#[test]
fn media_encoder_decoder_swappability_raw_and_custom_codec_128_roundtrip() {
    type CodecPair = (CodecId, Box<dyn MediaEncoder>, Box<dyn MediaDecoder>);
    let pairs: Vec<CodecPair> = vec![
        (
            CodecId::Raw,
            Box::new(RawBgraCodec::new()),
            Box::new(RawBgraCodec::new()),
        ),
        (
            CodecId::CustomFleet(CUSTOM_FLEET_DEMO_CODEC_ID),
            Box::new(CustomFleetCodec::new(CUSTOM_FLEET_DEMO_CODEC_ID)),
            Box::new(CustomFleetCodec::new(CUSTOM_FLEET_DEMO_CODEC_ID)),
        ),
    ];

    let t0 = Instant::now();
    for (codec_id, enc, mut dec) in pairs {
        let cfg = MediaEncoderConfig {
            codec_id,
            width: 16,
            height: 16,
            color_info: MediaColorInfo::Srgb,
            target_fps: 60,
            bitrate_kbps: 4_000,
            max_gop_frames: 30,
        };
        let mut sender = MediaGopSender::new(7, enc, cfg).expect("sender");
        let mut receiver = MediaGopReceiver::new();

        // Frame 1 (IDR -> STREAM_NEW) + Frame 2 (P-frame -> STREAM_APPEND).
        let f1_in = solid_bgra(16, 16, [0, 0, 255, 255], 1_000);
        let f2_in = solid_bgra(16, 16, [0, 255, 0, 255], 17_666);

        let frames1 = sender.submit_frame(&f1_in).expect("encode f1");
        assert_eq!(frames1.len(), 1);
        assert!(matches!(frames1[0], DataFrame::StreamNew(_)));
        let out1 = receiver.on_data_frame(frames1.into_iter().next().unwrap(), dec.as_mut(), t0);
        assert!(out1.reset_frame.is_none());
        assert!(out1.pli_msg.is_none());
        match out1.surface.expect("decoded f1") {
            DecodedSurface::BgraCpu {
                width,
                height,
                pts_us,
                data,
                ..
            } => {
                assert_eq!((width, height, pts_us), (16, 16, 1_000));
                assert_eq!(&data[0..4], &[0, 0, 255, 255]);
            }
            other => panic!("unexpected surface {other:?}"),
        }

        let frames2 = sender.submit_frame(&f2_in).expect("encode f2");
        assert_eq!(frames2.len(), 1);
        assert!(matches!(frames2[0], DataFrame::StreamAppend(_)));
        let out2 = receiver.on_data_frame(
            frames2.into_iter().next().unwrap(),
            dec.as_mut(),
            t0 + Duration::from_millis(16),
        );
        match out2.surface.expect("decoded f2") {
            DecodedSurface::BgraCpu { pts_us, data, .. } => {
                assert_eq!(pts_us, 17_666);
                assert_eq!(&data[0..4], &[0, 255, 0, 255]);
            }
            other => panic!("unexpected surface {other:?}"),
        }
    }
}

/// Verifies the full per-GOP stall/recovery & control lifecycle on custom `codec_id = 128`:
/// 1. `GOP #14` streams IDR + P-frame cleanly.
/// 2. `0x05 PATH_TELEMETRY` with `STALLED_50MS` proactively sheds `GOP #14`, emitting
///    `0x04 STREAM_RESET(ResetDirection::Outbound, ERR_STALE_GOP)`.
/// 3. Receiver ignores `ResetDirection::Outbound` for inbound GOP flush, flushes `GOP #14` when
///    `busd` delivers `ResetDirection::Inbound`, and rejects any late `GOP #14` P-frame with
///    `STREAM_RESET(ResetDirection::Inbound, ERR_STALE_GOP)`.
/// 4. Next frame opens `GOP #15` via `0x02 STREAM_NEW` carrying a fresh IDR and recovers cleanly!
/// 5. Rate-limited `Pli` strictly enforces `>= max(250 ms, 2 * srtt)` (both at 10 ms and 200 ms SRTT).
/// 6. `Visibility(false)` drops encode count and wire output to `0` immediately; `Visibility(true)`
///    resumes with a fresh IDR on `GOP #16`!
#[test]
fn gop14_stall_shed_err_stale_gop_to_gop15_idr_pli_rate_limit_and_visibility_zero_frames() {
    let codec_id = CodecId::CustomFleet(CUSTOM_FLEET_DEMO_CODEC_ID);
    let mut sender = MediaGopSender::new(
        42,
        Box::new(CustomFleetCodec::new(CUSTOM_FLEET_DEMO_CODEC_ID)),
        MediaEncoderConfig {
            codec_id,
            width: 8,
            height: 8,
            color_info: MediaColorInfo::Srgb,
            target_fps: 60,
            bitrate_kbps: 6_000,
            max_gop_frames: 60,
        },
    )
    .expect("sender");
    // Advance starting GOP ID to 13 so the next IDR opens GOP #14.
    sender.set_gop_id(13);
    let mut receiver = MediaGopReceiver::new();
    let mut decoder = CustomFleetCodec::new(CUSTOM_FLEET_DEMO_CODEC_ID);
    let t0 = Instant::now();

    // 1. Open GOP #14 with IDR + P-frame.
    let g14_idr = sender
        .submit_frame(&solid_bgra(8, 8, [10, 20, 30, 255], 100))
        .expect("g14 idr");
    assert_eq!(sender.current_gop_id(), 14);
    let DataFrame::StreamNew(ref raw14) = g14_idr[0] else {
        panic!("expected STREAM_NEW for GOP #14");
    };
    let (hdr14, unit14) = parse_gop_stream_new(raw14).expect("parse gop 14");
    assert_eq!(hdr14.gop_id, 14);
    assert_eq!(hdr14.codec_id, codec_id);
    assert!(unit14.flags.is_idr());

    let r14 = receiver.on_data_frame(g14_idr[0].clone(), &mut decoder, t0);
    assert!(r14.surface.is_some());
    assert_eq!(receiver.last_good_gop(), 14);

    let g14_p1 = sender
        .submit_frame(&solid_bgra(8, 8, [40, 50, 60, 255], 200))
        .expect("g14 p1");
    assert!(matches!(g14_p1[0], DataFrame::StreamAppend(_)));

    // 2. Busd piggybacks STALLED_50MS telemetry -> sender sheds GOP #14 via ERR_STALE_GOP!
    let stall = PathTelemetry {
        srtt_us: 15_000,
        cwnd_bytes: 16_384,
        lost_packets: 2,
        max_datagram_payload: 1_192,
        tx_queue_age_ms: 62,
        flags: TELEMETRY_FLAG_STALLED_50MS,
        pacing_rate_kbps: 4_000,
    };
    let shed_frames = sender.handle_telemetry(stall);
    assert_eq!(sender.gops_shed(), 1);
    assert_eq!(
        shed_frames,
        vec![DataFrame::StreamReset {
            direction: ResetDirection::Outbound,
            error_code: ERR_STALE_GOP,
        }]
    );

    // Outbound STOP_SENDING (`ResetDirection::Outbound`) MUST NOT flush receiver's active inbound GOP #14.
    let ignored_out = receiver.on_data_frame(shed_frames[0].clone(), &mut decoder, t0);
    assert!(ignored_out.surface.is_none());
    assert_eq!(
        receiver.active_gop().expect("GOP #14 still active").gop_id,
        14
    );

    // Once `busd` delivers peer's QUIC RESET_STREAM as `ResetDirection::Inbound`, receiver flushes GOP #14.
    let reset_out = receiver.on_data_frame(
        DataFrame::StreamReset {
            direction: ResetDirection::Inbound,
            error_code: ERR_STALE_GOP,
        },
        &mut decoder,
        t0,
    );
    assert!(reset_out.surface.is_none());
    assert!(receiver.active_gop().is_none());

    // Any delayed P-frame from old GOP #14 arriving after reset is rejected with ERR_STALE_GOP + PLI!
    let late_p1_out = receiver.on_data_frame(
        g14_p1[0].clone(),
        &mut decoder,
        t0 + Duration::from_millis(5),
    );
    assert!(late_p1_out.surface.is_none());
    assert_eq!(
        late_p1_out.reset_frame,
        Some(DataFrame::StreamReset {
            direction: ResetDirection::Inbound,
            error_code: ERR_STALE_GOP,
        })
    );
    assert!(matches!(
        late_p1_out.pli_msg,
        Some(PairedControlMsg::Pli { .. })
    ));

    // 3. Next frame opens GOP #15 via 0x02 STREAM_NEW carrying a fresh IDR and recovers cleanly!
    let g15_idr = sender
        .submit_frame(&solid_bgra(8, 8, [0, 200, 255, 255], 300))
        .expect("g15 idr");
    assert_eq!(sender.current_gop_id(), 15);
    let DataFrame::StreamNew(ref raw15) = g15_idr[0] else {
        panic!("expected STREAM_NEW for GOP #15");
    };
    let (hdr15, unit15) = parse_gop_stream_new(raw15).expect("parse gop 15");
    assert_eq!(hdr15.gop_id, 15);
    assert!(unit15.flags.is_idr());

    let r15 = receiver.on_data_frame(
        g15_idr[0].clone(),
        &mut decoder,
        t0 + Duration::from_millis(10),
    );
    assert_eq!(receiver.last_good_gop(), 15);
    match r15.surface.expect("GOP #15 recovered") {
        DecodedSurface::BgraCpu { data, pts_us, .. } => {
            assert_eq!(pts_us, 300);
            assert_eq!(&data[0..4], &[0, 200, 255, 255]);
        }
        other => panic!("unexpected surface {other:?}"),
    }

    // Any stale GOP #14 STREAM_NEW arriving after GOP #15 is rejected with ERR_STALE_GOP!
    let stale14 = receiver.on_data_frame(
        g14_idr[0].clone(),
        &mut decoder,
        t0 + Duration::from_millis(20),
    );
    assert!(stale14.surface.is_none());
    assert_eq!(
        stale14.reset_frame,
        Some(DataFrame::StreamReset {
            direction: ResetDirection::Inbound,
            error_code: ERR_STALE_GOP,
        })
    );

    // 4. Rate-limited PLI strictly enforces `>= max(250 ms, 2 * srtt)`.
    let mut limiter = PliRateLimiter::new();
    let srtt_low = Duration::from_millis(10); // max(250ms, 20ms) = 250ms
    assert!(limiter.try_acquire(t0, srtt_low));
    assert!(!limiter.try_acquire(t0 + Duration::from_millis(249), srtt_low));
    assert!(limiter.try_acquire(t0 + Duration::from_millis(250), srtt_low));

    let srtt_high = Duration::from_millis(200); // max(250ms, 400ms) = 400ms
    let t1 = t0 + Duration::from_millis(250);
    assert!(!limiter.try_acquire(t1 + Duration::from_millis(399), srtt_high));
    assert!(limiter.try_acquire(t1 + Duration::from_millis(400), srtt_high));

    // 5. Visibility(false) pauses immediately: 0 frames encoded, 0 wire bytes!
    let encoded_before_hide = sender.frames_encoded();
    sender
        .handle_control(PairedControlMsg::Visibility { visible: false })
        .expect("hide");
    assert!(!sender.is_visible());
    for i in 0..10 {
        let out = sender
            .submit_frame(&solid_bgra(8, 8, [255, 0, 0, 255], 400 + i))
            .expect("hidden submit");
        assert!(out.is_empty(), "Visibility(false) must emit 0 wire frames");
    }
    assert_eq!(
        sender.frames_encoded(),
        encoded_before_hide,
        "Visibility(false) must encode 0 frames"
    );

    // Visibility(true) resumes with a fresh IDR on GOP #16!
    sender
        .handle_control(PairedControlMsg::Visibility { visible: true })
        .expect("show");
    let resumed = sender
        .submit_frame(&solid_bgra(8, 8, [0, 255, 0, 255], 500))
        .expect("resumed submit");
    assert_eq!(resumed.len(), 1);
    assert_eq!(sender.current_gop_id(), 16);
    assert!(matches!(resumed[0], DataFrame::StreamNew(_)));
}

/// Verifies `dial_data_socket_split` over a real Unix socket using cross-platform `SCM_RIGHTS`
/// (`local_sock::send_split_pair` / `recv_split_pair`) AND drives `RemoteMediaProvider` inside
/// `StageApp` with a 2-plane NV12 frame over custom `codec_id = 128`, confirming Tick `N` upload
/// (`M9`) and accurate BT.709 GPU rendering through `stage_quad_nv12.wgsl`!
#[test]
fn dial_data_socket_split_and_remote_media_provider_nv12_renders_on_tick_n() {
    let gpu = glyph_gpu::gpu::test_device::context();
    let dir = private_dir("media-split-nv12");
    std::fs::set_permissions(&dir.0, std::fs::Permissions::from_mode(0o700)).expect("chmod");
    let sock_path = dir.0.join("data.sock");
    let listener = UnixListener::bind(&sock_path).expect("bind data.sock");

    let (mut ctrl_peer, ctrl_pass) = UnixStream::pair().expect("ctrl pair");
    let (mut data_peer, data_pass) = UnixStream::pair().expect("data pair");

    let server = thread::spawn(move || {
        let (stream, _) = listener.accept().expect("accept");
        let mut reader = BufReader::new(stream.try_clone().expect("clone"));
        let mut req_line = String::new();
        reader.read_line(&mut req_line).expect("read req");
        let req: serde_json::Value = serde_json::from_str(req_line.trim()).expect("req json");
        assert_eq!(req["op"], "open");
        assert_eq!(req["paired_control"], true);
        assert_eq!(req["mode"], "latest_wins");
        let reply = b"{\"ok\":true,\"mode\":\"latest_wins\",\"paired_control\":true}\n";
        send_split_pair(&stream, reply, &ctrl_pass, &data_pass).expect("send split pair");
        // Kept open until the dial has them: macOS can flush a socket whose sender closed its
        // copy while it was still in transit, and the receiver then reads EOF at once.
        (ctrl_pass, data_pass)
    });

    let (ctrl_cli, data_cli) =
        dial_data_socket_split(&sock_path, "node-1", "stage.media/v1", "latest_wins")
            .expect("dial split");
    drop(server.join().expect("server join"));

    let wake = Arc::new(WakeSignal::default());
    let mut app = test_app_waking(&dir.0, wake.waker());
    app.live_config.anim.enabled = false;
    app.live_config.dock.collapsed = true;
    app.live_config.dock.minimap_visible = false;
    let compositor = StageCompositor::new(&gpu, wgpu::TextureFormat::Bgra8UnormSrgb);
    app.shared_pipelines = Some(Arc::clone(compositor.shared_pipelines()));
    app.shared_atlas = Some(Arc::clone(compositor.shared_atlas()));
    app.compositor = Some(compositor);

    let out_a = *app.wm.outputs.keys().next().expect("output A");
    let ws_a1 = app.wm.outputs[&out_a].active_workspace;
    app.install_output_hud_layers(out_a);
    app.screens.register_test_output(out_a, (320, 240));
    app.wm.dispatch(WmAction::ResizeOutput {
        output: out_a,
        logical_size: (320.0, 240.0),
        scale_factor: 1.0,
    });
    app.drain_wm_effects();

    let sid = app.alloc_surface_id();
    let tex_id = app.alloc_texture_id();
    let media_provider = RemoteMediaProvider::from_split_streams(
        sid,
        tex_id,
        ctrl_cli,
        data_cli,
        Box::new(CustomFleetCodec::new(CUSTOM_FLEET_DEMO_CODEC_ID)),
        "node-1/stage.media/v1".to_owned(),
        Some("video".to_owned()),
        app.make_wake_fn(),
    )
    .expect("RemoteMediaProvider");
    let (_win_id, _) = app
        .register_provider_window_split(
            HostProvider::RemoteMedia(Box::new(media_provider)),
            Some(ws_a1),
            SplitPlacement::Default,
            true,
        )
        .expect("register media window");
    app.wm.dispatch(WmAction::ToggleFullscreen);
    app.drain_wm_effects();

    // Send Hello on ctrl_fd + a solid BT.709 limited-range green NV12 frame matching the
    // fullscreen 320x240 output on data_fd! BT.709 limited green (R=0, G=255, B=0): Y=173, Cb=42, Cr=26.
    let w0 = wake.count();
    write_ctrl_msg(
        &mut ctrl_peer,
        &PairedControlMsg::Hello {
            session_id: 9,
            meta: glyph_port::SurfaceMeta {
                title: "live nv12 stream".to_owned(),
                ..glyph_port::SurfaceMeta::default()
            },
            codec_id: CUSTOM_FLEET_DEMO_CODEC_ID,
            color_info: MediaColorInfo::Bt709Limited.to_u8(),
            width: 320,
            height: 240,
        },
    )
    .expect("hello");

    let mut sender = MediaGopSender::new(
        9,
        Box::new(CustomFleetCodec::new(CUSTOM_FLEET_DEMO_CODEC_ID)),
        MediaEncoderConfig {
            codec_id: CodecId::CustomFleet(CUSTOM_FLEET_DEMO_CODEC_ID),
            width: 320,
            height: 240,
            color_info: MediaColorInfo::Bt709Limited,
            target_fps: 60,
            bitrate_kbps: 4_000,
            max_gop_frames: 60,
        },
    )
    .expect("sender");
    let nv12_green = MediaFrameInput::Nv12Cpu {
        width: 320,
        height: 240,
        y_stride: 320,
        uv_stride: 320,
        color_info: MediaColorInfo::Bt709Limited,
        pts_us: 1_000,
        y_plane: vec![173u8; 320 * 240],
        uv_plane: [42u8, 26u8].repeat(160 * 120),
    };
    let wire_frames = sender.submit_frame(&nv12_green).expect("encode nv12");
    for f in &wire_frames {
        write_data_frame(&mut data_peer, f).expect("write data");
    }

    // Wait for background media thread wake, then run ONE Stage tick (Tick N!):
    // M9 invariant: mailbox drains BEFORE upload_provider_pixels -> uploads NV12 & commits on Tick N!
    let mut cur_wake = w0;
    let mut clock = Instant::now();
    loop {
        cur_wake = wake.wait_since(cur_wake, "nv12 frame decoded");
        clock += Duration::from_millis(16);
        let _ = app.tick_frame_with_gpu(clock, &gpu);
        let uploaded = app
            .providers
            .get(&sid)
            .and_then(|p| p.as_provider().external_texture())
            .is_some();
        if uploaded {
            break;
        }
    }

    let desc = app
        .providers
        .get(&sid)
        .and_then(|p| p.as_provider().external_texture())
        .expect("NV12 texture registered on Tick N");
    assert_eq!((desc.width, desc.height), (320, 240));

    // Render via StageApp's real production output capture path and verify center pixel is bright green!
    let shot_path = dir.0.join("nv12-tick-n.png");
    app.capture_output_png_with_gpu(&gpu, Some(out_a), shot_path.to_str().unwrap())
        .expect("capture NV12 on Tick N");
    let img = glyph_text::png_io::open_png_rgba8(&shot_path).expect("decode png");
    let (iw, ih) = img.dimensions();
    assert_eq!((iw, ih), (320, 240));
    let px = img.get_pixel(iw / 2, ih / 2);
    assert!(
        px[0] <= 15 && px[1] >= 240 && px[2] <= 15 && px[3] >= 250,
        "NV12 green pixel expected ~[0,255,0,255], got {px:?}"
    );
}

/// End-to-end generalized GPU fence retirement inside `StageApp`: proves a `SurfaceSlotPool` slot
/// leased by `RemoteMediaProvider` is NOT returned to the pool while awaiting
/// `gpu.queue.on_submitted_work_done`, and IS reclaimed once GPU work finishes and
/// `StageApp::flush_completed_gpu_releases` runs!
#[test]
fn stage_app_generalized_gpu_fence_retires_surface_lease_only_after_submitted_work_done() {
    let gpu = glyph_gpu::gpu::test_device::context();
    let dir = private_dir("stage-gpu-fence");
    let wake = Arc::new(WakeSignal::default());
    let mut app = test_app_waking(&dir.0, wake.waker());

    let pool = SurfaceSlotPool::new(vec![10u32, 20u32, 30u32]);
    let (_, _, lease0) = pool.acquire().expect("slot 0");
    assert_eq!(pool.free_count(), 2);

    // Queue a real GPU render pass via StageCompositor so the queue has live work, then attach
    // the retired lease via StageApp's generalized `gpu_retirer`.
    let mut comp = StageCompositor::new(&gpu, glyph_compose::OFFSCREEN_FORMAT);
    let _ = comp.render_to_rgba(
        &gpu,
        32,
        32,
        &glyph_compose::ComposeFrame {
            output_id: glyph_wm::OutputId(1),
            camera: crate::screens::default_camera_for_viewport((32.0, 32.0)),
            clear_color: [0.1, 0.2, 0.3, 1.0],
            windows: &[],
            hud_layers: &[],
            drag_hint: None,
            glyph_mode: None,
        },
    );

    app.gpu_retirer.push(GpuFenceToken::Lease(lease0));
    app.schedule_pending_gpu_releases_with(&gpu);

    // Immediately after `schedule` (before the GPU callback fires via `device.poll`),
    // `flush(None)` MUST return `(false, empty)` and the slot MUST remain held at free_count == 2!
    let (early_flushed, early_releases) = app.gpu_retirer.flush(None);
    assert!(
        !early_flushed && early_releases.is_empty(),
        "flush(None) before GPU callback fires must return (false, empty)"
    );
    assert_eq!(
        pool.free_count(),
        2,
        "SurfaceLease must remain held until on_submitted_work_done completes and StageApp flushes"
    );

    let _ = gpu.device.poll(wgpu::PollType::wait_indefinitely());
    assert!(app.flush_completed_gpu_releases_with(&gpu));
    assert_eq!(
        pool.free_count(),
        3,
        "SurfaceLease must return slot 0 to pool after on_submitted_work_done + flush"
    );
}

/// End-to-end `StageApp` SurfacePort GPU-fence test (cross-platform Linux + macOS): proves that
/// when a displayed `ExternalRingProvider` GPU surface is replaced, `HostProvider::take_retired_gpu_tokens`
/// -> `GpuFenceRetirer` -> `StageApp::emit_retired_gpu_releases` holds
/// `SurfacePortResponse::GpuFrameReleased` until `gpu.queue.on_submitted_work_done` fires, and
/// delivers it to the connected `SurfacePortClient` once flushed.
#[test]
fn stage_app_surface_port_gpu_fence_emits_release_only_after_submitted_work_done() {
    use glyph_port::frame_ring::{ExternalSurfaceEvent, SurfacePortClient, SurfacePortResponse};
    use glyph_port::{GpuSurfaceHandle, PixelFormat, SurfaceMeta};

    let gpu = glyph_gpu::gpu::test_device::context();
    let dir = private_dir("stage-sp-fence");
    let sock = dir.0.join("surface.sock");
    let wake = Arc::new(WakeSignal::default());
    let mut app = test_app_waking(&dir.0, wake.waker());
    app.opts.surface_socket = Some(sock.clone());
    app.bind_surface_port();
    assert!(app.frame_ring.is_some(), "SurfacePort must be bound");

    let mut client = SurfacePortClient::connect_gpu_only(
        &sock,
        SurfaceMeta {
            title: "gpu-fence-test".to_owned(),
            ..SurfaceMeta::default()
        },
        64,
        64,
        PixelFormat::Bgra8,
        true,
    )
    .expect("connect gpu-only client");

    // Wait until StageApp accepts the producer and binds an ExternalRingProvider.
    let mut cur_wake = 0;
    let ring_sid = loop {
        app.drain_frame_ring_events();
        if let Some((&sid, _)) = app
            .providers
            .iter()
            .find(|(_, p)| matches!(p, HostProvider::ExternalRing(_)))
        {
            break sid;
        }
        cur_wake = wake.wait_since(cur_wake, "SurfacePort producer connect");
    };

    // Present GPU frame #1 (id=701, serial=1), then replace it with GPU frame #2 (id=702, serial=2)
    // so frame #1 enters `ExternalRingProvider::retired_gpu`.
    if let Some(HostProvider::ExternalRing(ring)) = app.providers.get_mut(&ring_sid) {
        let port = ring.port_surface();
        ring.handle_ring_event(ExternalSurfaceEvent::GpuFrame {
            surface: port,
            handle: GpuSurfaceHandle::IoSurface {
                iosurface_id: 701,
                width: 64,
                height: 64,
                format: PixelFormat::Bgra8,
                premultiplied: true,
            },
            serial: 1,
            ack_configure: None,
            scale_factor: Some(2.0),
            src_crop: None,
            overlay: None,
        });
        assert!(ring.take_gpu_surface().is_some());
        ring.mark_gpu_presented(64, 64, true);

        ring.handle_ring_event(ExternalSurfaceEvent::GpuFrame {
            surface: port,
            handle: GpuSurfaceHandle::IoSurface {
                iosurface_id: 702,
                width: 64,
                height: 64,
                format: PixelFormat::Bgra8,
                premultiplied: true,
            },
            serial: 2,
            ack_configure: None,
            scale_factor: Some(2.0),
            src_crop: None,
            overlay: None,
        });
        assert!(ring.take_gpu_surface().is_some());
        ring.mark_gpu_presented(64, 64, true);
    } else {
        panic!("expected ExternalRingProvider");
    }

    // Queue real GPU work so `on_submitted_work_done` tracks a live submission, then route
    // retired tokens through `StageApp::collect_retired_buffers` -> `schedule_pending_gpu_releases`.
    let mut comp = StageCompositor::new(&gpu, glyph_compose::OFFSCREEN_FORMAT);
    let _ = comp.render_to_rgba(
        &gpu,
        32,
        32,
        &glyph_compose::ComposeFrame {
            output_id: glyph_wm::OutputId(1),
            camera: crate::screens::default_camera_for_viewport((32.0, 32.0)),
            clear_color: [0.1, 0.2, 0.3, 1.0],
            windows: &[],
            hud_layers: &[],
            drag_hint: None,
            glyph_mode: None,
        },
    );

    app.collect_retired_buffers();
    app.schedule_pending_gpu_releases_with(&gpu);
    assert_eq!(
        app.gpu_retirer.in_flight_count(),
        1,
        "SurfacePortGpu token must be scheduled on gpu_retirer"
    );

    // Before GPU work completion + flush, no GpuFrameReleased may be emitted.
    let early = client.poll_responses();
    assert!(
        !early
            .iter()
            .any(|r| matches!(r, SurfacePortResponse::GpuFrameReleased { .. })),
        "GpuFrameReleased must not fire before GPU fence completes: {early:?}"
    );

    let _ = gpu.device.poll(wgpu::PollType::wait_indefinitely());
    assert!(app.flush_completed_gpu_releases_with(&gpu));

    // Producer must now receive `GpuFrameReleased { iosurface_id: 701, serial: 1 }`.
    let wait = Duration::from_secs(5);
    loop {
        match client.recv_response_timeout(wait) {
            Some(SurfacePortResponse::GpuFrameReleased {
                iosurface_id,
                serial,
            }) => {
                assert_eq!((iosurface_id, serial), (701, 1));
                break;
            }
            Some(_) => continue,
            None => panic!("timed out waiting for GpuFrameReleased over SurfacePort"),
        }
    }
}

/// Verifies `[CONFIG_ONLY, IDR]` multi-unit frames stay on ONE GOP (`StreamNew(CONFIG_ONLY)`
/// followed by `StreamAppend(IDR)` on the exact same `gop_id`) and that `MediaGopReceiver`
/// updates `last_good_gop` when the appended IDR decodes.
#[test]
fn config_only_plus_idr_stays_on_single_gop_and_updates_last_good_gop() {
    use crate::media::{EncodedUnit, MediaDecoderConfig, UnitFlags};

    struct ConfigThenIdrCodec {
        saw_config: bool,
    }

    impl MediaEncoder for ConfigThenIdrCodec {
        fn codec_id(&self) -> CodecId {
            CodecId::CustomFleet(129)
        }
        fn configure(&mut self, _cfg: MediaEncoderConfig) -> Result<(), String> {
            Ok(())
        }
        fn reconfigure_bitrate(&mut self, _bitrate_kbps: u32) -> Result<(), String> {
            Ok(())
        }
        fn request_idr(&mut self) {}
        fn encode(&mut self, frame: &MediaFrameInput) -> Result<Vec<EncodedUnit>, String> {
            Ok(vec![
                EncodedUnit {
                    codec_id: CodecId::CustomFleet(129),
                    gop_id: 0,
                    frame_seq: 0,
                    pts_us: frame.pts_us(),
                    flags: UnitFlags::CONFIG_ONLY,
                    payload: vec![0xCA, 0xFE],
                },
                EncodedUnit {
                    codec_id: CodecId::CustomFleet(129),
                    gop_id: 0,
                    frame_seq: 0,
                    pts_us: frame.pts_us(),
                    flags: UnitFlags::IDR,
                    payload: vec![1, 2, 3, 4],
                },
            ])
        }
    }

    impl MediaDecoder for ConfigThenIdrCodec {
        fn codec_id(&self) -> CodecId {
            CodecId::CustomFleet(129)
        }
        fn configure(&mut self, _cfg: MediaDecoderConfig) -> Result<(), String> {
            Ok(())
        }
        fn decode(&mut self, unit: &EncodedUnit) -> Result<Option<DecodedSurface>, String> {
            if unit.flags.is_config_only() {
                self.saw_config = true;
                return Ok(None);
            }
            if !self.saw_config {
                return Err("IDR decoded without CONFIG_ONLY parameter sets".to_owned());
            }
            Ok(Some(DecodedSurface::BgraCpu {
                width: 2,
                height: 2,
                stride: 8,
                premultiplied: false,
                pts_us: unit.pts_us,
                data: vec![0xFF; 16],
            }))
        }
        fn flush_gop(&mut self) {
            self.saw_config = false;
        }
    }

    let mut sender = MediaGopSender::new(
        1,
        Box::new(ConfigThenIdrCodec { saw_config: false }),
        MediaEncoderConfig {
            codec_id: CodecId::CustomFleet(129),
            width: 2,
            height: 2,
            ..MediaEncoderConfig::default()
        },
    )
    .expect("sender");
    let wire = sender
        .submit_frame(&solid_bgra(2, 2, [1, 2, 3, 255], 500))
        .expect("submit");
    assert_eq!(wire.len(), 2);
    assert_eq!(
        sender.current_gop_id(),
        1,
        "[CONFIG_ONLY, IDR] must NOT increment gop_id twice"
    );
    assert!(matches!(wire[0], DataFrame::StreamNew(_)));
    assert!(matches!(wire[1], DataFrame::StreamAppend(_)));

    let mut receiver = MediaGopReceiver::new();
    let mut dec = ConfigThenIdrCodec { saw_config: false };
    let t0 = Instant::now();
    let out0 = receiver.on_data_frame(wire[0].clone(), &mut dec, t0);
    assert!(out0.surface.is_none());
    assert!(out0.reset_frame.is_none());
    assert_eq!(receiver.last_good_gop(), 0);

    let out1 = receiver.on_data_frame(wire[1].clone(), &mut dec, t0);
    assert!(out1.surface.is_some(), "appended IDR must decode cleanly");
    assert!(out1.reset_frame.is_none());
    assert_eq!(
        receiver.last_good_gop(),
        1,
        "last_good_gop must advance when IDR arrives on StreamAppend"
    );
}

/// Verifies `dial_data_socket_split` surfaces structured `{"ok":false,"code":...}` refusals even
/// when the server sends 0 FDs, AND that `HostProvider::RemoteMedia` switching from `GpuHandle`
/// to `BgraCpu` cleanly retires the previous `SurfaceLease` onto `take_retired_gpu_tokens()`.
#[test]
fn split_dial_surfaces_zero_fd_refusal_and_bgra_switch_retires_gpu_lease() {
    use std::io::Write as _;

    // 1. 0-FD refusal JSON must NOT be masked by "expected 2 fds, received 0".
    let dir = private_dir("split-refusal");
    std::fs::set_permissions(&dir.0, std::fs::Permissions::from_mode(0o700)).expect("chmod");
    let sock_path = dir.0.join("data.sock");
    let listener = UnixListener::bind(&sock_path).expect("bind");
    let srv = thread::spawn(move || {
        let (mut stream, _) = listener.accept().expect("accept");
        let mut reader = BufReader::new(stream.try_clone().expect("clone"));
        let mut line = String::new();
        reader.read_line(&mut line).expect("read");
        stream
            .write_all(b"{\"ok\":false,\"code\":\"not_found\",\"message\":\"no listener\"}\n")
            .expect("write refusal");
    });
    let err =
        dial_data_socket_split(&sock_path, "node-1", "stage.video/v1", "latest_wins").unwrap_err();
    srv.join().expect("join");
    assert!(
        err.contains("not_found") && err.contains("no listener"),
        "expected structured JSON refusal, got: {err}"
    );

    // 2. Switching RemoteMediaProvider from GpuHandle -> BgraCpu MUST retire active_gpu_lease!
    let (_ctrl_srv, ctrl_cli) = UnixStream::pair().expect("ctrl");
    let (_data_srv, data_cli) = UnixStream::pair().expect("data");
    let wake: Arc<dyn Fn() + Send + Sync> = Arc::new(|| {});
    let mut media = RemoteMediaProvider::from_split_streams(
        SurfaceId(99),
        990,
        ctrl_cli,
        data_cli,
        Box::new(RawBgraCodec::new()),
        "test-switch".to_owned(),
        None,
        wake,
    )
    .expect("media");

    let pool = SurfaceSlotPool::new(vec![1u32, 2u32]);
    let (_, _, lease0) = pool.acquire().expect("slot 0");
    assert_eq!(pool.free_count(), 1);
    media.inject_surface_for_test(DecodedSurface::GpuHandle {
        handle: glyph_port::GpuSurfaceHandle::IoSurface {
            iosurface_id: 77,
            width: 4,
            height: 4,
            format: glyph_port::PixelFormat::Bgra8,
            premultiplied: false,
        },
        pts_us: 1,
        lease: lease0,
    });
    assert!(media.drain_mailbox());
    let mut slot = HostProvider::RemoteMedia(Box::new(media));
    // Simulate successful GPU import -> lease0 becomes active_gpu_lease.
    assert!(slot.upload_gpu_with_errors(&mut |_, _| Ok(()), None));
    assert_eq!(pool.free_count(), 1, "active_gpu_lease still held");
    assert!(slot.take_retired_gpu_tokens().is_empty());

    // Now switch to CPU BGRA frame -> upload_pixels_with MUST retire lease0 onto GPU fence!
    if let HostProvider::RemoteMedia(m) = &mut slot {
        m.inject_surface_for_test(DecodedSurface::BgraCpu {
            width: 4,
            height: 4,
            stride: 16,
            premultiplied: false,
            pts_us: 2,
            data: vec![0xAA; 64],
        });
        assert!(m.drain_mailbox());
    }
    assert!(slot.upload_pixels_with(&mut |_, _| true));
    let retired = slot.take_retired_gpu_tokens();
    assert_eq!(
        retired.len(),
        1,
        "switching GpuHandle -> BgraCpu must retire active_gpu_lease onto GPU fence"
    );
    assert_eq!(
        pool.free_count(),
        1,
        "lease0 still held inside retired token until GPU fence drops it"
    );
    drop(retired);
    assert_eq!(
        pool.free_count(),
        2,
        "dropping retired token reclaims slot 0"
    );
}

/// `I3` regression test: `create_media_decoder` selects the right codec, rejects unsupported
/// codecs cleanly (and never returns the unimplemented Linux HW stub), `RawBgraCodec::configure`
/// rejects wrong codecs, and `RemoteMediaProvider::from_split_streams_auto` dynamically picks
/// `Raw` vs `CustomFleet(128)` and closes cleanly on unsupported codecs without a PLI storm.
#[test]
fn media_codec_selection_rejects_unsupported_and_auto_negotiates_from_stream() {
    use crate::media::{create_media_decoder, MediaDecoderConfig};

    assert_eq!(
        create_media_decoder(CodecId::Raw)
            .expect("Raw decoder")
            .codec_id(),
        CodecId::Raw
    );
    assert_eq!(
        create_media_decoder(CodecId::CustomFleet(CUSTOM_FLEET_DEMO_CODEC_ID))
            .expect("CustomFleet decoder")
            .codec_id(),
        CodecId::CustomFleet(CUSTOM_FLEET_DEMO_CODEC_ID)
    );
    assert!(create_media_decoder(CodecId::Av1Reserved).is_err());
    assert!(create_media_decoder(CodecId::Rle4).is_err());
    #[cfg(not(target_os = "macos"))]
    {
        assert!(
            create_media_decoder(CodecId::H264AnnexB).is_err(),
            "Linux must gate out the unimplemented LinuxHwDecoder stub"
        );
        assert!(create_media_decoder(CodecId::HevcAnnexB).is_err());
    }

    // RawBgraCodec::configure must reject non-Raw codecs immediately.
    let mut raw = RawBgraCodec::new();
    assert!(MediaDecoder::configure(
        &mut raw,
        MediaDecoderConfig {
            codec_id: CodecId::Av1Reserved,
            width: 16,
            height: 16,
            color_info: MediaColorInfo::Srgb,
        }
    )
    .is_err());

    // 1. Auto-negotiated Raw stream over split FDs decodes cleanly without hardcoded CustomFleet.
    let (mut ctrl_srv, ctrl_cli) = UnixStream::pair().expect("ctrl");
    let (mut data_srv, data_cli) = UnixStream::pair().expect("data");
    let wake = Arc::new(WakeSignal::default());
    let mut media = RemoteMediaProvider::from_split_streams_auto(
        SurfaceId(101),
        1010,
        ctrl_cli,
        data_cli,
        "auto-raw".to_owned(),
        None,
        wake.waker(),
    )
    .expect("auto media");

    let w0 = wake.count();
    write_ctrl_msg(
        &mut ctrl_srv,
        &PairedControlMsg::Hello {
            session_id: 1,
            meta: glyph_port::SurfaceMeta::default(),
            codec_id: CodecId::Raw.to_u8(),
            color_info: MediaColorInfo::Srgb.to_u8(),
            width: 4,
            height: 4,
        },
    )
    .expect("hello raw");
    let mut raw_sender = MediaGopSender::new(
        1,
        Box::new(RawBgraCodec::new()),
        MediaEncoderConfig {
            codec_id: CodecId::Raw,
            width: 4,
            height: 4,
            ..MediaEncoderConfig::default()
        },
    )
    .expect("raw sender");
    for f in raw_sender
        .submit_frame(&solid_bgra(4, 4, [1, 2, 3, 255], 100))
        .expect("encode raw")
    {
        write_data_frame(&mut data_srv, &f).expect("write raw");
    }
    wake.wait_since(w0, "auto-negotiated Raw frame");
    assert!(media.drain_mailbox());
    let frame = media
        .take_pixel_frame()
        .expect("Raw frame decoded via auto codec selection");
    assert_eq!((frame.width, frame.height), (4, 4));
    assert_eq!(&frame.data[..4], &[1, 2, 3, 255]);

    // 2. Unsupported codec in Hello closes cleanly without a PLI storm.
    let (mut bad_ctrl_srv, bad_ctrl_cli) = UnixStream::pair().expect("ctrl");
    let (_bad_data_srv, bad_data_cli) = UnixStream::pair().expect("data");
    let wake_bad = Arc::new(WakeSignal::default());
    let mut bad_media = RemoteMediaProvider::from_split_streams_auto(
        SurfaceId(102),
        1020,
        bad_ctrl_cli,
        bad_data_cli,
        "auto-bad".to_owned(),
        None,
        wake_bad.waker(),
    )
    .expect("bad auto media");
    let wb0 = wake_bad.count();
    write_ctrl_msg(
        &mut bad_ctrl_srv,
        &PairedControlMsg::Hello {
            session_id: 2,
            meta: glyph_port::SurfaceMeta::default(),
            codec_id: CodecId::Av1Reserved.to_u8(),
            color_info: MediaColorInfo::Bt709Limited.to_u8(),
            width: 16,
            height: 16,
        },
    )
    .expect("hello unsupported");
    wake_bad.wait_since(wb0, "unsupported codec close");
    let _ = bad_media.drain_mailbox();
    assert!(
        !bad_media.is_open(),
        "unsupported codec must close stream cleanly instead of looping PLIs"
    );
}

/// `I7` regression test: monotonic `frame_seq` gap flushes GOP + sends PLI, duplicate orphan
/// appends do not spam `StreamReset(ResetDirection::Inbound)`, RFC 1982 `gop_id` wraparound works cleanly,
/// and a restarted `session_id` on the same channel resets GOP tracking cleanly.
#[test]
fn media_receiver_detects_frame_seq_gap_suppresses_orphan_resets_and_handles_wrap_and_session_restart(
) {
    let codec_id = CodecId::CustomFleet(CUSTOM_FLEET_DEMO_CODEC_ID);
    let mut sender = MediaGopSender::new(
        10,
        Box::new(CustomFleetCodec::new(CUSTOM_FLEET_DEMO_CODEC_ID)),
        MediaEncoderConfig {
            codec_id,
            width: 8,
            height: 8,
            color_info: MediaColorInfo::Srgb,
            target_fps: 60,
            bitrate_kbps: 4_000,
            max_gop_frames: 60,
        },
    )
    .expect("sender");
    let mut receiver = MediaGopReceiver::new();
    let mut decoder = CustomFleetCodec::new(CUSTOM_FLEET_DEMO_CODEC_ID);
    let t0 = Instant::now();

    let f1 = sender
        .submit_frame(&solid_bgra(8, 8, [10, 0, 0, 255], 1))
        .unwrap();
    let f2 = sender
        .submit_frame(&solid_bgra(8, 8, [20, 0, 0, 255], 2))
        .unwrap(); // DROPPED!
    let f3 = sender
        .submit_frame(&solid_bgra(8, 8, [30, 0, 0, 255], 3))
        .unwrap();
    let f4 = sender
        .submit_frame(&solid_bgra(8, 8, [40, 0, 0, 255], 4))
        .unwrap();
    let _ = f2;

    // Frame 1 (seq 1) decodes cleanly.
    assert!(receiver
        .on_data_frame(f1[0].clone(), &mut decoder, t0)
        .surface
        .is_some());
    // Frame 3 (seq 3, gap after seq 1!) MUST flush GOP, emit StreamReset(ResetDirection::Inbound), and emit PLI!
    let gap = receiver.on_data_frame(f3[0].clone(), &mut decoder, t0 + Duration::from_millis(16));
    assert!(gap.surface.is_none());
    assert_eq!(
        gap.reset_frame,
        Some(DataFrame::StreamReset {
            direction: ResetDirection::Inbound,
            error_code: ERR_STALE_GOP,
        })
    );
    assert!(matches!(
        gap.pli_msg,
        Some(PairedControlMsg::Pli { ref reason, .. }) if reason == "frame_seq_gap"
    ));

    // Subsequent orphan append (Frame 4) from the already-reset GOP MUST NOT emit a duplicate
    // StreamReset(ResetDirection::Inbound) that could clobber recovery GOP 2!
    let orphan =
        receiver.on_data_frame(f4[0].clone(), &mut decoder, t0 + Duration::from_millis(32));
    assert!(orphan.surface.is_none());
    assert!(
        orphan.reset_frame.is_none(),
        "orphan append after already-reset GOP must suppress duplicate StreamReset(ResetDirection::Inbound)"
    );

    // RFC 1982 wraparound: starting near u32::MAX, stepping u32::MAX -> 1 -> 2 MUST be accepted
    // as newer while an older u32::MAX arriving after 1 is rejected as stale!
    let mut wrap_receiver = MediaGopReceiver::new();
    let mut wrap_decoder = CustomFleetCodec::new(CUSTOM_FLEET_DEMO_CODEC_ID);
    sender.set_gop_id(u32::MAX - 1);
    sender
        .handle_control(PairedControlMsg::Pli {
            last_good_gop: 1,
            reason: "wrap".to_owned(),
        })
        .unwrap();
    let g_max = sender
        .submit_frame(&solid_bgra(8, 8, [50, 0, 0, 255], 5))
        .unwrap();
    assert_eq!(sender.current_gop_id(), u32::MAX);
    assert!(wrap_receiver
        .on_data_frame(
            g_max[0].clone(),
            &mut wrap_decoder,
            t0 + Duration::from_secs(1)
        )
        .surface
        .is_some());
    assert_eq!(wrap_receiver.last_good_gop(), u32::MAX);

    sender
        .handle_control(PairedControlMsg::Pli {
            last_good_gop: u32::MAX,
            reason: "wrap2".to_owned(),
        })
        .unwrap();
    let g_wrapped = sender
        .submit_frame(&solid_bgra(8, 8, [60, 0, 0, 255], 6))
        .unwrap();
    assert_eq!(sender.current_gop_id(), 1);
    assert!(wrap_receiver
        .on_data_frame(
            g_wrapped[0].clone(),
            &mut wrap_decoder,
            t0 + Duration::from_secs(2)
        )
        .surface
        .is_some());
    assert_eq!(wrap_receiver.last_good_gop(), 1);
    // Late u32::MAX arriving after wrapped GOP 1 is rejected as stale!
    let stale_max = wrap_receiver.on_data_frame(
        g_max[0].clone(),
        &mut wrap_decoder,
        t0 + Duration::from_secs(2) + Duration::from_millis(16),
    );
    assert!(stale_max.surface.is_none());
    assert_eq!(
        stale_max.reset_frame,
        Some(DataFrame::StreamReset {
            direction: ResetDirection::Inbound,
            error_code: ERR_STALE_GOP,
        })
    );

    // Peer restart with new session_id = 99 starting back at gop_id = 1 MUST be accepted cleanly!
    let mut restarted = MediaGopSender::new(
        99,
        Box::new(CustomFleetCodec::new(CUSTOM_FLEET_DEMO_CODEC_ID)),
        MediaEncoderConfig {
            codec_id,
            width: 8,
            height: 8,
            color_info: MediaColorInfo::Srgb,
            target_fps: 60,
            bitrate_kbps: 4_000,
            max_gop_frames: 60,
        },
    )
    .expect("restarted sender");
    let restart_f = restarted
        .submit_frame(&solid_bgra(8, 8, [0, 255, 255, 255], 7))
        .unwrap();
    let restart_out = wrap_receiver.on_data_frame(
        restart_f[0].clone(),
        &mut wrap_decoder,
        t0 + Duration::from_secs(3),
    );
    assert!(restart_out.surface.is_some());
    assert!(restart_out.reset_frame.is_none());
}

/// `I8` regression test: `MediaGopSender` only mutates state AFTER framing succeeds (re-arming
/// IDR on oversize AU failure), and applies stall hysteresis (single shed per stall episode +
/// `max_inflight_frames = 2` drop cap while stalled).
#[test]
fn media_gop_sender_preserves_state_on_framing_error_and_enforces_stall_hysteresis() {
    // 1. Oversize Raw frame (> 2 MiB MAX_AU_PAYLOAD_BYTES) fails encode_gop_stream_new cleanly
    //    WITHOUT bumping current_gop_id / frames_encoded, and re-arms IDR for next valid frame.
    let mut raw_sender = MediaGopSender::new(
        1,
        Box::new(RawBgraCodec::new()),
        MediaEncoderConfig {
            codec_id: CodecId::Raw,
            width: 1024,
            height: 1024, // 4 MiB > 2 MiB cap
            ..MediaEncoderConfig::default()
        },
    )
    .expect("raw sender");
    let huge_frame = solid_bgra(1024, 1024, [1, 2, 3, 255], 10);
    assert!(raw_sender.submit_frame(&huge_frame).is_err());
    assert_eq!(
        raw_sender.current_gop_id(),
        0,
        "failed framing must NOT bump current_gop_id"
    );
    assert_eq!(
        raw_sender.frames_encoded(),
        0,
        "failed framing must NOT bump frames_encoded"
    );
    // Next smaller frame MUST emit a fresh StreamNew IDR on gop_id = 1!
    let small_out = raw_sender
        .submit_frame(&solid_bgra(16, 16, [4, 5, 6, 255], 20))
        .expect("recovery frame");
    assert_eq!(raw_sender.current_gop_id(), 1);
    assert!(matches!(small_out[0], DataFrame::StreamNew(_)));

    // 2. Stall hysteresis: repeated STALLED_50MS ticks shed ONCE per episode, cap in-flight
    //    frames while stalled to 2, and resume normally after healthy telemetry clears the stall.
    let mut sender = MediaGopSender::new(
        2,
        Box::new(CustomFleetCodec::new(CUSTOM_FLEET_DEMO_CODEC_ID)),
        MediaEncoderConfig {
            codec_id: CodecId::CustomFleet(CUSTOM_FLEET_DEMO_CODEC_ID),
            width: 8,
            height: 8,
            ..MediaEncoderConfig::default()
        },
    )
    .expect("sender");
    let _ = sender
        .submit_frame(&solid_bgra(8, 8, [1, 1, 1, 255], 1))
        .unwrap();
    let stalled = PathTelemetry {
        srtt_us: 20_000,
        cwnd_bytes: 16_384,
        lost_packets: 1,
        max_datagram_payload: 1_192,
        tx_queue_age_ms: 60,
        flags: TELEMETRY_FLAG_STALLED_50MS,
        pacing_rate_kbps: 2_000,
    };
    assert_eq!(sender.handle_telemetry(stalled).len(), 1);
    assert_eq!(sender.gops_shed(), 1);
    // Repeated STALLED_50MS ticks during the same stall episode MUST NOT shed again!
    assert!(sender.handle_telemetry(stalled).is_empty());
    assert!(sender.handle_telemetry(stalled).is_empty());
    assert_eq!(sender.gops_shed(), 1);

    // While stalled, at most max_inflight_frames = 2 frames emit; 3rd & 4th drop cleanly.
    assert_eq!(
        sender
            .submit_frame(&solid_bgra(8, 8, [2, 2, 2, 255], 2))
            .unwrap()
            .len(),
        1
    );
    assert_eq!(
        sender
            .submit_frame(&solid_bgra(8, 8, [3, 3, 3, 255], 3))
            .unwrap()
            .len(),
        1
    );
    assert!(
        sender
            .submit_frame(&solid_bgra(8, 8, [4, 4, 4, 255], 4))
            .unwrap()
            .is_empty(),
        "3rd frame during persistent stall must drop cleanly under max_inflight_frames = 2"
    );

    // Healthy telemetry clears stall episode -> frames emit again and next stall sheds once.
    let healthy = PathTelemetry {
        tx_queue_age_ms: 5,
        flags: 0,
        ..stalled
    };
    assert!(sender.handle_telemetry(healthy).is_empty());
    assert_eq!(
        sender
            .submit_frame(&solid_bgra(8, 8, [5, 5, 5, 255], 5))
            .unwrap()
            .len(),
        1
    );
    assert_eq!(sender.handle_telemetry(stalled).len(), 1);
    assert_eq!(sender.gops_shed(), 2);
}

/// `I5` regression test: `RemoteMediaProvider::connect_split_background` returns immediately
/// without blocking the caller thread, and dropping a provider whose peer stopped reading
/// `ctrl_fd` returns promptly (never stalling 2s on a write mutex!).
#[test]
fn remote_media_background_dial_and_drop_never_block_ui_thread() {
    let wake = Arc::new(WakeSignal::default());
    let t0 = Instant::now();
    let (gate_tx, gate_rx) = std::sync::mpsc::channel::<()>();
    let mut media = RemoteMediaProvider::connect_split_background(
        SurfaceId(103),
        1030,
        "bg-slow".to_owned(),
        None,
        wake.waker(),
        move || {
            let _ = gate_rx.recv_timeout(Duration::from_secs(2));
            Err("simulated refusal".to_owned())
        },
    )
    .expect("spawn bg dial");
    assert!(
        t0.elapsed() < Duration::from_millis(200),
        "connect_split_background must return immediately without blocking UI thread"
    );
    let w0 = wake.count();
    let _ = gate_tx.send(());
    wake.wait_since(w0, "bg dial failure wake");
    let _ = media.drain_mailbox();
    assert!(!media.is_open());

    // Dropping a provider after flooding ctrl_fd to a non-reading peer must return immediately!
    let (_ctrl_srv, ctrl_cli) = UnixStream::pair().expect("ctrl");
    let (_data_srv, data_cli) = UnixStream::pair().expect("data");
    let mut stalled = RemoteMediaProvider::from_split_streams(
        SurfaceId(104),
        1040,
        ctrl_cli,
        data_cli,
        Box::new(RawBgraCodec::new()),
        "stalled-peer".to_owned(),
        None,
        Arc::new(|| {}),
    )
    .expect("stalled");
    for i in 0..64 {
        stalled.handle_message(glyph_port::CompositorMessage::Input {
            surface: SurfaceId(104),
            event: glyph_port::SurfaceInput::Paste(format!("payload-{i}-{}", "a".repeat(2048))),
        });
    }
    let drop_t0 = Instant::now();
    drop(stalled);
    assert!(
        drop_t0.elapsed() < Duration::from_millis(500),
        "RemoteMediaProvider::drop must never block on a stalled ctrl_fd writer"
    );
}

#[test]
fn remote_custom_cursor_lru_cache_evicts_least_recently_used_entry_only() {
    use super::input::{BoundedLruCache, REMOTE_CURSOR_CACHE_CAP};

    let mut cache = BoundedLruCache::<(String, u64), u32>::new(REMOTE_CURSOR_CACHE_CAP);
    for i in 1..=(REMOTE_CURSOR_CACHE_CAP as u64) {
        cache.insert(("workstation".to_owned(), i), i as u32);
    }
    assert_eq!(cache.len(), REMOTE_CURSOR_CACHE_CAP);

    // Promote entry #1 to most-recently-used before inserting entry #33.
    assert_eq!(cache.get(&("workstation".to_owned(), 1)), Some(1));
    cache.insert(("workstation".to_owned(), 33), 33);

    // True LRU (#2) is evicted; #1 and #3..=#33 remain warm (no 32-entry clear-all flush!).
    assert_eq!(cache.len(), REMOTE_CURSOR_CACHE_CAP);
    assert!(
        !cache.contains(&("workstation".to_owned(), 2)),
        "least-recently-used entry (#2) must be evicted"
    );
    assert!(
        cache.contains(&("workstation".to_owned(), 1)),
        "recently accessed entry (#1) must survive eviction"
    );
    for i in 3..=33u64 {
        assert!(
            cache.contains(&("workstation".to_owned(), i)),
            "warm entry #{i} must not be cleared on single eviction"
        );
    }

    // Re-inserting an existing key updates recency without growing or evicting anything.
    cache.insert(("workstation".to_owned(), 3), 300);
    assert_eq!(cache.len(), REMOTE_CURSOR_CACHE_CAP);
    assert_eq!(cache.get(&("workstation".to_owned(), 3)), Some(300));
}

#[test]
fn remote_media_cursor_shape_triggers_immediate_refresh_on_hovered_output_without_cursor_moved() {
    use glyph_wm::{OutputId, SplitPlacement};

    use crate::app::control::tests::test_app;
    use crate::input::HoverOwner;
    use crate::media::RemoteCursorShape;

    let dir = private_dir("cursor-immediate");
    let mut app = test_app(&dir.0);
    let out_id = app.wm.outputs.keys().copied().next().expect("output");
    app.install_output_hud_layers(out_id);
    let ws_id = app.wm.workspaces.keys().copied().next().expect("workspace");

    let (_ctrl_peer, ctrl) = UnixStream::pair().expect("ctrl");
    let (_data_peer, data) = UnixStream::pair().expect("data");
    let sid = app.alloc_surface_id();
    let tex = app.alloc_texture_id();
    let mut media = RemoteMediaProvider::from_split_streams(
        sid,
        tex,
        ctrl,
        data,
        Box::new(RawBgraCodec::new()),
        "media:peer/stage.desk.screen/v1".to_owned(),
        None,
        Arc::new(|| {}),
    )
    .expect("media");
    media.set_remote_host("peer".to_owned());
    let (win_id, _) = app
        .register_provider_window_split(
            HostProvider::RemoteMedia(Box::new(media)),
            Some(ws_id),
            SplitPlacement::Default,
            true,
        )
        .expect("register window");

    let shape = |hash: u64| RemoteCursorShape {
        hash,
        width: 4,
        height: 4,
        hotspot_x: 1,
        hotspot_y: 1,
        rgba: vec![0xff; 64],
    };

    // Hover over the remote-media window on `out_id` — send NO further CursorMoved events.
    app.pointer_router
        .set_hovered_for_test(Some(HoverOwner::WindowSurface(win_id, sid)));
    app.pointer_output = Some(out_id);

    // 1. Distinct cursor shape arriving in mailbox refreshes the hovered output immediately!
    if let Some(HostProvider::RemoteMedia(m)) = app.providers.get(&sid) {
        m.inject_cursor_shape_for_test(shape(0x1111));
    }
    let out1 = app.drain_remote_stream_events_with_event_loop(None);
    assert!(out1.changed);
    assert_eq!(
        out1.hovered_cursors_refreshed, 1,
        "new cursor_shape in drain_mailbox must immediately refresh hovered output"
    );
    assert_eq!(
        app.remote_cursor_applied,
        vec![(out_id, "peer".to_owned(), 0x1111)],
        "refresh must invoke set_output_remote_cursor with the resolved output, host, and hash"
    );

    // 2. Subsequent drain with no new shape or duplicate hash performs zero redundant refreshes.
    let out2 = app.drain_remote_stream_events_with_event_loop(None);
    assert_eq!(out2.hovered_cursors_refreshed, 0);
    if let Some(HostProvider::RemoteMedia(m)) = app.providers.get(&sid) {
        m.inject_cursor_shape_for_test(shape(0x1111));
    }
    let out3 = app.drain_remote_stream_events_with_event_loop(None);
    assert_eq!(out3.hovered_cursors_refreshed, 0);
    assert_eq!(app.remote_cursor_applied.len(), 1);

    // 3. Cursor shape arriving while NOT hovering `sid` does not refresh any output.
    app.pointer_router.set_hovered_for_test(None);
    if let Some(HostProvider::RemoteMedia(m)) = app.providers.get(&sid) {
        m.inject_cursor_shape_for_test(shape(0x2222));
    }
    let out4 = app.drain_remote_stream_events_with_event_loop(None);
    assert!(out4.changed);
    assert_eq!(out4.hovered_cursors_refreshed, 0);
    assert_eq!(app.remote_cursor_applied.len(), 1);

    // 4. Cursor shape while pointer is on a different output does not refresh the wrong output.
    app.pointer_router
        .set_hovered_for_test(Some(HoverOwner::WindowSurface(win_id, sid)));
    app.pointer_output = Some(OutputId(999));
    if let Some(HostProvider::RemoteMedia(m)) = app.providers.get(&sid) {
        m.inject_cursor_shape_for_test(shape(0x3333));
    }
    let out5 = app.drain_remote_stream_events_with_event_loop(None);
    assert_eq!(out5.hovered_cursors_refreshed, 0);
    assert_eq!(app.remote_cursor_applied.len(), 1);

    // 5. Restoring pointer_output to `out_id` refreshes immediately on the next distinct shape.
    app.pointer_output = Some(out_id);
    if let Some(HostProvider::RemoteMedia(m)) = app.providers.get(&sid) {
        m.inject_cursor_shape_for_test(shape(0x4444));
    }
    let out6 = app.drain_remote_stream_events_with_event_loop(None);
    assert_eq!(out6.hovered_cursors_refreshed, 1);
    assert_eq!(
        app.remote_cursor_applied,
        vec![
            (out_id, "peer".to_owned(), 0x1111),
            (out_id, "peer".to_owned(), 0x4444),
        ]
    );
}
