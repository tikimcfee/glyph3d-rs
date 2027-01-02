//! Linux Wayland (`kwin_wayland` / `xdg-desktop-portal-kde`) multi-monitor capture & EIS backend.

mod desk_cursor;
mod eis;
mod inhibit;
pub(crate) mod kde_backend;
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

use crate::display::{filter_physical_streams, VirtualSlotId, WorkerDisplayClient};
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
    display_client: Option<Arc<WorkerDisplayClient>>,
    virtual_alloc: Option<(VirtualSlotId, u64)>,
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
        let dc_cb = self.display_client.clone();
        let alloc = self.virtual_alloc;
        Some(Box::new(move |w: u16, h: u16, scale_pct: u16| {
            if let Ok(guard) = pw_cb.lock() {
                if let Some(ref handle) = *guard {
                    handle.request_resize(0, w, h);
                }
            }
            if let (Some(ref client), Some((slot, epoch))) = (&dc_cb, alloc) {
                if let Err(err) = client.update_virtual_geometry(
                    slot,
                    epoch,
                    u32::from(w),
                    u32::from(h),
                    scale_pct,
                ) {
                    log::warn!(
                        "g3d-desk display: update_virtual_geometry slot {} ({w}x{h} @ {scale_pct}%) failed: {err}",
                        slot.0
                    );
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
/// Opens XDG Desktop Portal + PipeWire + EIS, coordinates virtual-monitor layout and physical
/// stream exclusion through the supervisor's [`crate::display::DisplayController`] via
/// `display_client`, and hands multi-monitor listener registration, caller verification, and
/// session lifecycle to [`run_multi_monitor_desk_worker`].
///
/// # Errors
/// Returns an error if the portal, PipeWire, or primary encoder setup fails.
pub fn run_linux_desk_worker(
    ctrl_stream: UnixStream,
    data_stream: UnixStream,
    cfg: MultiMonitorWorkerConfig,
    worker_stop: Option<Arc<StopSignal>>,
    display_client: Option<Arc<WorkerDisplayClient>>,
) -> Result<(), String> {
    if worker_stop.as_ref().is_some_and(|s| s.is_stopped()) {
        send_shutdown_close(ctrl_stream, data_stream, WORKER_SHUTDOWN_REASON);
        return Ok(());
    }

    let assigned_alloc = display_client
        .as_ref()
        .and_then(|c| c.assigned_allocation());

    // Acquire desktop idle/DPMS + suspend inhibition synchronously (waking any dimmed/DPMS
    // display before opening the portal), then supervise silence across all connected monitors so
    // parked hidden or untouched panes still release cookies and let monitors sleep/refresh.
    let idle_guard = inhibit::IdleInhibitGuard::start(
        &format!("Remote desktop stream ({})", cfg.caller),
        cfg.inhibit_grace,
    );
    let activity = idle_guard.observer();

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
        if cfg.virtual_output {
            if let (Some(ref client), Some((slot, epoch))) = (&display_client, assigned_alloc) {
                if portal_res.is_ok() {
                    client.prepare_virtual_close(slot, epoch);
                }
            }
        }
        drop(portal_res);
        if cfg.virtual_output {
            if let (Some(ref client), Some((slot, epoch))) = (&display_client, assigned_alloc) {
                client.finish_virtual_close(slot, epoch);
            }
        }
        send_shutdown_close(ctrl_stream, data_stream, WORKER_SHUTDOWN_REASON);
        drop(idle_guard);
        return Ok(());
    }
    let mut portal = portal_res?;

    if cfg.virtual_output {
        if let (Some(ref client), Some((slot, epoch))) = (&display_client, assigned_alloc) {
            let (hint, init_w, init_h) = portal.streams.first().map_or((None, 0, 0), |s| {
                (s.mapping_id.as_deref(), s.width, s.height)
            });
            match client.register_virtual(slot, epoch, hint, init_w, init_h, 100) {
                Ok((topology_gen, mapping_id, pos)) => {
                    log::info!(
                        "g3d-desk display: registered virtual slot {} ({mapping_id}) at {:?} (gen={topology_gen})",
                        slot.0,
                        pos
                    );
                    if let Some(s0) = portal.streams.first_mut() {
                        s0.position = Some(pos);
                        if s0.mapping_id.is_none() {
                            s0.mapping_id = Some(mapping_id);
                        }
                    }
                }
                Err(err) => {
                    log::warn!(
                        "g3d-desk display: register_virtual slot {} failed ({err}); continuing",
                        slot.0
                    );
                }
            }
        }
    } else {
        // Never attach PipeWire or spawn sibling panes for daemon-owned virtual outputs (or
        // unmanaged `Virtual-*` outputs when physical monitors exist).
        let excluded_ids = display_client.as_ref().map_or_else(Vec::new, |client| {
            match client.get_excluded_virtuals() {
                Ok(ids) => ids,
                Err(err) => {
                    log::warn!(
                        "g3d-desk display: failed fetching excluded virtual outputs ({err}); falling back to init list"
                    );
                    client.initial_excluded_mapping_ids().to_vec()
                }
            }
        });
        let (kept_streams, dropped_virtuals) = filter_physical_streams(
            std::mem::take(&mut portal.streams),
            |s| s.mapping_id.as_deref(),
            &excluded_ids,
        );
        if !dropped_virtuals.is_empty() {
            log::info!(
                "g3d-desk screen: excluded {} virtual output(s) from physical capture ({})",
                dropped_virtuals.len(),
                dropped_virtuals.join(", "),
            );
        }
        portal.streams = kept_streams;
    }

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

    let virtual_output = cfg.virtual_output;
    let backend = Arc::new(LinuxDeskBackend {
        monitors,
        mailboxes,
        pw_shared: Arc::clone(&pw_shared),
        display_client: display_client.clone(),
        virtual_alloc: assigned_alloc,
        eis_hub,
        activity,
        virtual_output,
    });

    let res = run_multi_monitor_desk_worker(backend, ctrl_stream, data_stream, cfg, worker_stop);
    drop(idle_guard);

    if let Some(handle) = pw_shared.lock().unwrap_or_else(|e| e.into_inner()).take() {
        handle.stop();
    }

    // Notify the supervisor's `DisplayController` right before and right after dropping the portal
    // session so remaining virtual slots compact immediately and deliberate mid-session physical
    // monitor toggles are preserved when the last virtual output (`1 -> 0`) closes.
    if virtual_output {
        if let (Some(ref client), Some((slot, epoch))) = (&display_client, assigned_alloc) {
            client.prepare_virtual_close(slot, epoch);
        }
    }
    drop(portal);
    if virtual_output {
        if let (Some(ref client), Some((slot, epoch))) = (&display_client, assigned_alloc) {
            client.finish_virtual_close(slot, epoch);
        }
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
    let (kept_streams, _) = filter_physical_streams(
        std::mem::take(&mut portal.streams),
        |s| s.mapping_id.as_deref(),
        &[],
    );
    portal.streams = kept_streams;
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
