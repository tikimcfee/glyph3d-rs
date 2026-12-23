//! Linux Wayland (`kwin_wayland` / `xdg-desktop-portal-kde`) multi-monitor capture & EIS backend.

mod eis;
mod kscreen;
mod portal;
mod pw_audio;
mod pw_capture;

use std::os::fd::AsRawFd;
use std::os::unix::net::UnixStream;
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::Duration;

use glyph_media::{create_media_encoder, CodecId, DeskMonitorSpec, MediaFrameInput};

pub use portal::{probe_portal_summary, reset_saved_tokens};
pub use pw_audio::spawn_pipewire_audio_capture;

use crate::data_sock::DataSockListener;
use crate::hostname_short;
use crate::session::{
    run_desk_session, DeskSessionConfig, FrameMailbox, InputSink, NullInputSink, ResizeCallback,
};

/// Run one ephemeral Linux desktop KVM worker session supporting `1..N` per-monitor streams.
///
/// Monitor 0 streams directly on `(ctrl_stream, data_stream)`. Whenever the KDE portal returns
/// additional monitors (`index >= 1`), the worker registers ephemeral `data.sock` listeners
/// (`stage.desk.mon.<pid>.<idx>/v1`) sharing the same portal session, PipeWire core, EIS hub, and
/// CUDA primary context, and advertises them via `PairedControlMsg::DeskMonitors` so Stage opens
/// one independent pane per monitor automatically.
///
/// # Errors
/// Returns an error if the portal, PipeWire, or primary encoder setup fails.
#[expect(
    clippy::too_many_arguments,
    reason = "ephemeral worker entrypoint receives flat CLI session options"
)]
pub fn run_linux_desk_worker(
    virtual_output: bool,
    caller: &str,
    data_sock_path: &Path,
    ctrl_stream: UnixStream,
    data_stream: UnixStream,
    codec_id: CodecId,
    target_fps: u16,
    bitrate_kbps: u32,
    min_bitrate_kbps: u32,
    max_bitrate_kbps: u32,
) -> Result<(), String> {
    // For virtual outputs on KDE Plasma, snapshot live physical outputs BEFORE opening the portal
    // so we can keep disabled physical monitors off, prevent KWin from overlapping `Virtual-*`
    // onto an active physical display, and preserve any mid-session physical monitor toggles.
    let mut kscreen_guard = if virtual_output {
        kscreen::KscreenVirtualGuard::capture_before()
    } else {
        None
    };

    // Watch `ctrl_stream` for viewer disconnect while waiting on KDE portal setup (D5).
    let portal_cancel = Arc::new(AtomicBool::new(false));
    let portal_done = Arc::new(AtomicBool::new(false));
    let watch_cancel = Arc::clone(&portal_cancel);
    let watch_done = Arc::clone(&portal_done);
    let watch_stream = ctrl_stream.try_clone().ok();
    let cancel_watcher = watch_stream.and_then(|s| {
        thread::Builder::new()
            .name("g3d-portal-watch".to_owned())
            .spawn(move || {
                while !watch_done.load(Ordering::Acquire) {
                    let mut pfd = libc::pollfd {
                        fd: s.as_raw_fd(),
                        events: libc::POLLHUP | libc::POLLERR | libc::POLLRDHUP,
                        revents: 0,
                    };
                    // SAFETY: valid stack `libc::pollfd`.
                    let rc = unsafe { libc::poll(&mut pfd, 1, 200) };
                    if rc > 0
                        && (pfd.revents & (libc::POLLHUP | libc::POLLERR | libc::POLLRDHUP)) != 0
                    {
                        watch_cancel.store(true, Ordering::Release);
                        break;
                    }
                }
            })
            .ok()
    });

    let portal_res = portal::open_portal_session(virtual_output, true, Some(portal_cancel));
    portal_done.store(true, Ordering::Release);
    if let Some(j) = cancel_watcher {
        let _ = j.join();
    }
    let mut portal = portal_res?;
    if let Some(ref mut guard) = kscreen_guard {
        let hint = portal.streams.first().and_then(|s| s.mapping_id.as_deref());
        guard.reconcile_after_spawn(hint);
    }
    let kscreen_shared = Arc::new(Mutex::new(kscreen_guard));

    let eis_fd = portal.take_eis_fd();
    let pw_fd = portal
        .take_pipewire_fd()
        .ok_or_else(|| "portal returned no PipeWire FD".to_owned())?;

    let stream_count = portal.streams.len();
    for (i, s) in portal.streams.iter().enumerate() {
        log::info!(
            "g3d-desk portal mon[{i}/{stream_count}] node={} size={}x{} pos={:?} virtual={} eis={}",
            s.node_id,
            s.width,
            s.height,
            s.position,
            virtual_output,
            eis_fd.is_some(),
        );
    }

    let eis_targets: Vec<eis::EisMonitorTarget> = portal
        .streams
        .iter()
        .map(|s| eis::EisMonitorTarget {
            desktop_w: s.width.min(u32::from(u16::MAX)) as u16,
            desktop_h: s.height.min(u32::from(u16::MAX)) as u16,
            mapping_id: s.mapping_id.clone(),
            position: s.position,
        })
        .collect();

    let eis_hub = eis_fd.and_then(|fd| match eis::EisHub::connect(fd, eis_targets) {
        Ok(hub) => Some(hub),
        Err(err) => {
            log::warn!("g3d-desk: EIS connect failed ({err}); continuing view-only");
            None
        }
    });

    let mailboxes: Vec<Arc<FrameMailbox>> = (0..stream_count)
        .map(|_| Arc::new(FrameMailbox::new()))
        .collect();
    let pw_targets: Vec<pw_capture::PwStreamTarget> = portal
        .streams
        .iter()
        .enumerate()
        .map(|(i, s)| pw_capture::PwStreamTarget {
            node_id: s.node_id,
            initial_size: (s.width, s.height),
            mailbox: Arc::clone(&mailboxes[i]),
        })
        .collect();

    let pw_handle = pw_capture::spawn_pipewire_multi_capture(pw_fd, pw_targets, target_fps)?;
    let pw_shared = Arc::new(Mutex::new(Some(pw_handle)));

    let host = hostname_short();
    let pid = std::process::id();

    // Register ephemeral per-monitor `data.sock` listeners for monitors `1..N` BEFORE sending
    // `DeskMonitors` on Monitor 0 so Stage can dial them immediately with zero race.
    let mut sibling_specs = Vec::new();
    let mut sibling_threads = Vec::new();

    for (idx, s) in portal.streams.iter().enumerate().skip(1) {
        let cap = format!("stage.desk.mon.{pid}.{idx}/v1");
        let w = s.width.min(u32::from(u16::MAX)) as u16;
        let h = s.height.min(u32::from(u16::MAX)) as u16;
        let (px, py) = s.position.unwrap_or((0, 0));
        match DataSockListener::register(data_sock_path, &cap, &["latest_wins"], true, 1) {
            Ok(mut listener) => {
                let label = format!("{host} monitor {}", idx + 1);
                sibling_specs.push(DeskMonitorSpec {
                    index: idx as u16,
                    label: label.clone(),
                    capability: cap.clone(),
                    width: w,
                    height: h,
                    x: px,
                    y: py,
                });
                let mb = Arc::clone(&mailboxes[idx]);
                let pw_cb = Arc::clone(&pw_shared);
                let sink: Box<dyn InputSink> = eis_hub.as_ref().map_or_else(
                    || Box::new(NullInputSink) as Box<dyn InputSink>,
                    |h| h.monitor_sink(idx),
                );
                let eff_codec = effective_codec_for_size(codec_id, w, h);
                let expected_caller = caller.to_owned();
                let join = thread::Builder::new()
                    .name(format!("g3d-desk-mon-{idx}"))
                    .spawn(move || {
                        // Bounded accept wait (15 s) and strict caller verification (m3) so an
                        // unrelated peer cannot hijack a sibling monitor channel.
                        match listener.accept_timeout(Duration::from_secs(15)) {
                            Ok(Some((notice, fds))) => {
                                if notice.caller != expected_caller {
                                    log::warn!(
                                        "g3d-desk mon[{idx}] rejected unexpected caller={} (expected={expected_caller})",
                                        notice.caller
                                    );
                                } else {
                                    let mut it = fds.into_iter();
                                    if let (Some(c_fd), Some(d_fd)) = (it.next(), it.next()) {
                                        drop(listener);
                                        match create_media_encoder(eff_codec) {
                                            Ok(enc) => {
                                                let _ = run_desk_session(
                                                    UnixStream::from(c_fd),
                                                    UnixStream::from(d_fd),
                                                    DeskSessionConfig {
                                                        title: label,
                                                        codec_id: eff_codec,
                                                        initial_width: w,
                                                        initial_height: h,
                                                        target_fps,
                                                        initial_bitrate_kbps: bitrate_kbps,
                                                        max_bitrate_kbps,
                                                        min_bitrate_kbps,
                                                        virtual_output: false,
                                                        max_virtual_dim: 4096,
                                                        sibling_monitors: Vec::new(),
                                                    },
                                                    enc,
                                                    Arc::clone(&mb),
                                                    sink,
                                                    None,
                                                );
                                            }
                                            Err(err) => {
                                                log::warn!(
                                                    "g3d-desk mon[{idx}] encoder init: {err}"
                                                );
                                            }
                                        }
                                    }
                                }
                            }
                            Ok(None) => {
                                log::info!("g3d-desk mon[{idx}] not dialed within 15 s; releasing");
                            }
                            Err(err) => {
                                log::warn!("g3d-desk mon[{idx}] accept failed: {err}");
                            }
                        }
                        mb.close();
                        if let Ok(guard) = pw_cb.lock() {
                            if let Some(ref handle) = *guard {
                                handle.disconnect_stream(idx);
                            }
                        }
                    })
                    .map_err(|e| format!("spawn sibling monitor thread {idx}: {e}"))?;
                sibling_threads.push(join);
            }
            Err(err) => {
                log::warn!("g3d-desk: failed registering sibling monitor {idx} ({cap}): {err}");
            }
        }
    }

    // Primary monitor 0 runs on the accepted `(ctrl_stream, data_stream)`.
    let s0 = &portal.streams[0];
    let init_w = s0.width.min(u32::from(u16::MAX)) as u16;
    let init_h = s0.height.min(u32::from(u16::MAX)) as u16;
    let eff_codec0 = effective_codec_for_size(codec_id, init_w, init_h);
    let encoder0 = create_media_encoder(eff_codec0)?;
    let sink0: Box<dyn InputSink> = eis_hub.as_ref().map_or_else(
        || Box::new(NullInputSink) as Box<dyn InputSink>,
        |h| h.monitor_sink(0),
    );

    let on_virtual_resize: Option<ResizeCallback> = if virtual_output {
        let pw_cb = Arc::clone(&pw_shared);
        let ks_cb = Arc::clone(&kscreen_shared);
        Some(Box::new(move |w: u16, h: u16, scale_pct: u16| {
            if let Ok(guard) = pw_cb.lock() {
                if let Some(ref handle) = *guard {
                    handle.request_resize(0, w, h);
                }
            }
            if scale_pct >= 100 {
                if let Ok(mut ks) = ks_cb.lock() {
                    if let Some(ref mut g) = *ks {
                        g.apply_virtual_scale(scale_pct);
                    }
                }
            }
        }))
    } else {
        None
    };

    let title0 = if virtual_output {
        format!("{host} virtual ({caller})")
    } else if stream_count > 1 {
        format!("{host} monitor 1")
    } else {
        format!("{host} desktop ({caller})")
    };

    let res = run_desk_session(
        ctrl_stream,
        data_stream,
        DeskSessionConfig {
            title: title0,
            codec_id: eff_codec0,
            initial_width: init_w,
            initial_height: init_h,
            target_fps,
            initial_bitrate_kbps: bitrate_kbps,
            max_bitrate_kbps,
            min_bitrate_kbps,
            virtual_output,
            max_virtual_dim: if eff_codec0 == CodecId::H264AnnexB {
                4096
            } else {
                7680
            },
            sibling_monitors: sibling_specs,
        },
        encoder0,
        Arc::clone(&mailboxes[0]),
        sink0,
        on_virtual_resize,
    );

    mailboxes[0].close();
    if let Ok(guard) = pw_shared.lock() {
        if let Some(ref handle) = *guard {
            handle.disconnect_stream(0);
        }
    }

    // Keep worker alive while any sibling monitor pane is still open, then exit immediately (0 MiB VRAM).
    for j in sibling_threads {
        let _ = j.join();
    }
    for mb in &mailboxes {
        mb.close();
    }
    if let Some(handle) = pw_shared.lock().unwrap_or_else(|e| e.into_inner()).take() {
        handle.stop();
    }

    // Snapshot live physical outputs right BEFORE closing the portal session, drop the portal
    // (removing `Virtual-*`), and only intervene if the user deliberately toggled a physical
    // monitor mid-session and KWin reverted it on teardown.
    let guard_opt = kscreen_shared
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .take();
    let before_close = guard_opt.as_ref().and_then(|g| g.snapshot_before_close());
    drop(portal);
    if let Some(guard) = guard_opt {
        guard.preserve_user_changes_after_drop(before_close);
    }
    res
}

fn effective_codec_for_size(codec_id: CodecId, w: u16, h: u16) -> CodecId {
    if codec_id == CodecId::H264AnnexB && (w > 4096 || h > 4096) {
        log::info!("g3d-desk: capture {w}x{h} exceeds H.264 4096 px limit; auto-upgrading to HEVC");
        CodecId::HevcAnnexB
    } else {
        codec_id
    }
}

/// Capture one RGBA frame via portal + PipeWire for `stage.desk.snapshot/v1`.
///
/// # Errors
/// Returns an error if the portal fails or no frame arrives within 5 seconds.
pub fn capture_single_rgba_frame(virtual_output: bool) -> Result<(u32, u32, Vec<u8>), String> {
    if virtual_output {
        return Err(
            "virtual source is unsupported for one-shot snapshots (avoids mutating display topology for a blank screen)"
                .to_owned(),
        );
    }
    let mut portal = portal::open_portal_session(false, false, None)?;
    let pw_fd = portal
        .take_pipewire_fd()
        .ok_or_else(|| "portal returned no PipeWire FD".to_owned())?;
    let s0 = portal
        .streams
        .first()
        .ok_or_else(|| "portal returned no streams".to_owned())?;
    let mailbox = Arc::new(FrameMailbox::new());
    let pw_handle = pw_capture::spawn_pipewire_multi_capture(
        pw_fd,
        vec![pw_capture::PwStreamTarget {
            node_id: s0.node_id,
            initial_size: (s0.width, s0.height),
            mailbox: Arc::clone(&mailbox),
        }],
        30,
    )?;

    let captured = mailbox
        .wait_frame_timeout(Duration::from_secs(5))
        .ok_or_else(|| "timed out waiting for first PipeWire frame for snapshot".to_owned())?;
    pw_handle.stop();
    frame_to_rgba(captured)
}

fn frame_to_rgba(frame: MediaFrameInput) -> Result<(u32, u32, Vec<u8>), String> {
    match frame {
        MediaFrameInput::BgraCpu {
            width,
            height,
            stride,
            data,
            ..
        } => {
            let w = u32::from(width);
            let h = u32::from(height);
            let row_bytes = (w * 4) as usize;
            let src_stride = stride as usize;
            let mut rgba = vec![0u8; (w * h * 4) as usize];
            for y in 0..h as usize {
                let src = &data[y * src_stride..y * src_stride + row_bytes];
                let dst = &mut rgba[y * row_bytes..(y + 1) * row_bytes];
                for (sp, dp) in src
                    .as_chunks::<4>()
                    .0
                    .iter()
                    .zip(dst.as_chunks_mut::<4>().0.iter_mut())
                {
                    dp[0] = sp[2]; // R
                    dp[1] = sp[1]; // G
                    dp[2] = sp[0]; // B
                    dp[3] = 255;
                }
            }
            Ok((w, h, rgba))
        }
        MediaFrameInput::Nv12Cpu {
            width,
            height,
            y_stride,
            uv_stride,
            y_plane,
            uv_plane,
            ..
        } => {
            let w = usize::from(width);
            let h = usize::from(height);
            let sy = y_stride as usize;
            let suv = uv_stride as usize;
            let mut rgba = vec![0u8; w * h * 4];
            let uv_rows = (uv_plane.len() / suv.max(1)).max(1);
            for y in 0..h {
                let uv_y = (y / 2).min(uv_rows - 1);
                for x in 0..w {
                    let yv = f32::from(y_plane[y * sy + x]);
                    let uv_off = uv_y * suv + (x & !1);
                    if uv_off + 1 >= uv_plane.len() {
                        continue;
                    }
                    let cb = f32::from(uv_plane[uv_off]) - 128.0;
                    let cr = f32::from(uv_plane[uv_off + 1]) - 128.0;
                    let r = (yv + 1.5748 * cr).clamp(0.0, 255.0) as u8;
                    let g = (yv - 0.1873 * cb - 0.4681 * cr).clamp(0.0, 255.0) as u8;
                    let b = (yv + 1.8556 * cb).clamp(0.0, 255.0) as u8;
                    let idx = (y * w + x) * 4;
                    rgba[idx] = r;
                    rgba[idx + 1] = g;
                    rgba[idx + 2] = b;
                    rgba[idx + 3] = 255;
                }
            }
            Ok((w as u32, h as u32, rgba))
        }
    }
}
