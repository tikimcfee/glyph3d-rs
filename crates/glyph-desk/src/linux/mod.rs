//! Linux Wayland (`kwin_wayland` / `xdg-desktop-portal-kde`) multi-monitor capture & EIS backend.

mod desk_cursor;
mod eis;
mod inhibit;
mod kscreen;
mod portal;
mod pw_audio;
mod pw_capture;
pub(crate) mod wayland_app;

use std::os::unix::net::UnixStream;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use glyph_media::frame_to_rgba;

pub use portal::{probe_portal_summary, reset_saved_tokens};
pub use pw_audio::{spawn_pipewire_audio_capture_target, IsolatedNullSink};

use crate::idle_policy::ActivityObserver;
use crate::session::{
    run_multi_monitor_desk_worker, watch_ctrl_hangup_during_setup, DeskHostBackend,
    DeskMonitorInfo, FrameMailbox, InputSink, MultiMonitorWorkerConfig, NullInputSink,
    ResizeCallback,
};
use crate::supervisor::{send_shutdown_close, StopSignal, WORKER_SHUTDOWN_REASON};

struct LinuxDeskBackend {
    monitors: Vec<DeskMonitorInfo>,
    mailboxes: Vec<Arc<FrameMailbox>>,
    pw_shared: Arc<Mutex<Option<pw_capture::PwCaptureHandle>>>,
    kscreen_shared: Arc<Mutex<Option<kscreen::KscreenVirtualGuard>>>,
    eis_hub: Option<eis::EisHub>,
    activity: Arc<dyn ActivityObserver>,
    virtual_output: bool,
}

impl DeskHostBackend for LinuxDeskBackend {
    fn monitors(&self) -> &[DeskMonitorInfo] {
        &self.monitors
    }

    fn mailbox(&self, idx: usize) -> Arc<FrameMailbox> {
        Arc::clone(&self.mailboxes[idx])
    }

    fn input_sink(&self, idx: usize) -> Box<dyn InputSink> {
        self.eis_hub.as_ref().map_or_else(
            || Box::new(NullInputSink) as Box<dyn InputSink>,
            |h| h.monitor_sink(idx),
        )
    }

    fn virtual_resize_callback(&self) -> Option<ResizeCallback> {
        if !self.virtual_output {
            return None;
        }
        let pw_cb = Arc::clone(&self.pw_shared);
        let ks_cb = Arc::clone(&self.kscreen_shared);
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
    }

    fn disconnect_monitor(&self, idx: usize) {
        if let Ok(guard) = self.pw_shared.lock() {
            if let Some(ref handle) = *guard {
                handle.disconnect_stream(idx);
            }
        }
    }

    fn activity_observer(&self) -> Option<Arc<dyn ActivityObserver>> {
        Some(Arc::clone(&self.activity))
    }
}

/// Run one ephemeral Linux desktop KVM worker session supporting `1..N` per-monitor streams.
///
/// Opens XDG Desktop Portal + PipeWire + EIS and hands multi-monitor listener registration,
/// caller verification, and session lifecycle to [`run_multi_monitor_desk_worker`].
///
/// # Errors
/// Returns an error if the portal, PipeWire, or primary encoder setup fails.
pub fn run_linux_desk_worker(
    ctrl_stream: UnixStream,
    data_stream: UnixStream,
    cfg: MultiMonitorWorkerConfig,
    worker_stop: Option<Arc<StopSignal>>,
) -> Result<(), String> {
    if worker_stop.as_ref().is_some_and(|s| s.is_stopped()) {
        send_shutdown_close(ctrl_stream, data_stream, WORKER_SHUTDOWN_REASON);
        return Ok(());
    }

    // Acquire desktop idle/DPMS + suspend inhibition synchronously (waking any dimmed/DPMS
    // display before opening the portal), then supervise silence across all connected monitors so
    // parked hidden or untouched panes still release cookies and let monitors sleep/refresh.
    let idle_guard = inhibit::IdleInhibitGuard::start(
        &format!("Remote desktop stream ({})", cfg.caller),
        cfg.inhibit_grace,
    );
    let activity = idle_guard.observer();

    // For virtual outputs on KDE Plasma, snapshot live physical outputs BEFORE opening the portal
    // so we can keep disabled physical monitors off, prevent KWin from overlapping `Virtual-*`
    // onto an active physical display, and preserve any mid-session physical monitor toggles.
    let mut kscreen_guard = if cfg.virtual_output {
        kscreen::KscreenVirtualGuard::capture_before()
    } else {
        None
    };

    // Watch `ctrl_stream` for viewer disconnect AND `worker_stop` for `SIGTERM`/`SIGINT` while
    // waiting on KDE portal setup (D5), so daemon restarts unwind immediately instead of stalling
    // until systemd's `TimeoutStopSec`.
    let portal_cancel = Arc::new(AtomicBool::new(false));
    let cancel_guard = watch_ctrl_hangup_during_setup(&ctrl_stream, Arc::clone(&portal_cancel));
    let portal_stop_hook = worker_stop.as_ref().map(|stop| {
        let cancel = Arc::clone(&portal_cancel);
        stop.on_stop(move || {
            cancel.store(true, Ordering::Release);
        })
    });
    let portal_res = portal::open_portal_session(cfg.virtual_output, true, Some(portal_cancel));
    drop(portal_stop_hook);
    drop(cancel_guard);
    if worker_stop.as_ref().is_some_and(|s| s.is_stopped()) {
        drop(portal_res);
        send_shutdown_close(ctrl_stream, data_stream, WORKER_SHUTDOWN_REASON);
        drop(idle_guard);
        return Ok(());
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
            cfg.virtual_output,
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

    let mailboxes: Vec<Arc<FrameMailbox>> = (0..stream_count)
        .map(|_| Arc::new(FrameMailbox::new()))
        .collect();
    let fatal_mailboxes = mailboxes.clone();
    let eis_hub = eis_fd.and_then(|fd| {
        match eis::EisHub::connect(
            fd,
            eis_targets,
            Some(Box::new(move |err: String| {
                log::error!("g3d-desk: EIS input hub failed ({err}); closing desk session");
                for mb in &fatal_mailboxes {
                    mb.close_with_error(err.clone());
                }
            })),
        ) {
            Ok(hub) => Some(hub),
            Err(err) => {
                log::warn!("g3d-desk: EIS connect failed ({err}); continuing view-only");
                None
            }
        }
    });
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

    let pw_handle = pw_capture::spawn_pipewire_multi_capture(pw_fd, pw_targets, cfg.target_fps)?;
    let pw_shared = Arc::new(Mutex::new(Some(pw_handle)));

    let monitors: Vec<DeskMonitorInfo> = portal
        .streams
        .iter()
        .map(|s| {
            let (x, y) = s.position.unwrap_or((0, 0));
            DeskMonitorInfo {
                width: s.width.min(u32::from(u16::MAX)) as u16,
                height: s.height.min(u32::from(u16::MAX)) as u16,
                x,
                y,
            }
        })
        .collect();

    let backend = Arc::new(LinuxDeskBackend {
        monitors,
        mailboxes,
        pw_shared: Arc::clone(&pw_shared),
        kscreen_shared: Arc::clone(&kscreen_shared),
        eis_hub,
        activity,
        virtual_output: cfg.virtual_output,
    });

    let res = run_multi_monitor_desk_worker(backend, ctrl_stream, data_stream, cfg, worker_stop);
    drop(idle_guard);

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
    frame_to_rgba(&captured)
}
