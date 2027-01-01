//! Single-instance host daemon (`glyph-appboxd`) supervising the Linux micro-VM, `:5000`
//! control sideband epoch, `:5001` Stage remote relay, and headless `IOKit` sleep/wake hooks.

use std::io::{BufRead, BufReader, Read, Write};
use std::os::unix::net::UnixStream;
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use glyph_appbox_ctl::{read_message, write_message, CtlMessage};
use glyph_vz_bridge::{
    DiskConfig, LinuxVmConfig, PowerMonitor, ShareConfig, VmEvent, VmState, VzVm, VzVsockStream,
};
use local_sock::{current_euid, verify_peer_uid, BindOptions, BoundSocket};
use serde::{Deserialize, Serialize};

use crate::config::{daemon_socket_path, runtime_socket_dir, stage_control_socket, AppBoxConfig};
use crate::lifecycle::{
    connect_epoch_with_retry, handle_power_event, load_or_create_machine_id, restore_or_cold_boot,
    validate_save_preconditions, BootOutcome, CheckpointManifest, PowerAction,
};
use crate::remote_relay::{ControlPortNotifier, VsockRemoteRelay};

/// NDJSON request sent by `glyph-appbox` CLI to `glyph-appboxd`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "cmd", rename_all = "snake_case")]
pub enum DaemonRequest {
    Ping,
    Status,
    Ps,
    Run {
        argv: Vec<String>,
        #[serde(default)]
        cwd: Option<String>,
        #[serde(default)]
        env: Vec<(String, String)>,
    },
    StopVm,
    SaveGolden,
    Shutdown,
}

/// NDJSON reply returned by `glyph-appboxd`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct DaemonResponse {
    pub ok: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub result: Option<serde_json::Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

impl DaemonResponse {
    #[must_use]
    pub fn ok(result: serde_json::Value) -> Self {
        Self {
            ok: true,
            result: Some(result),
            error: None,
        }
    }

    #[must_use]
    pub fn err(msg: impl Into<String>) -> Self {
        Self {
            ok: false,
            result: None,
            error: Some(msg.into()),
        }
    }
}

/// Send one synchronous [`DaemonRequest`] to the running `glyph-appboxd` for `group`.
pub fn send_daemon_request(group: &str, req: &DaemonRequest) -> Result<DaemonResponse, String> {
    let sock_path = daemon_socket_path(group)?;
    send_daemon_request_to(&sock_path, req)
}

/// Send one synchronous [`DaemonRequest`] to an explicit daemon Unix socket path.
pub fn send_daemon_request_to(
    sock_path: &Path,
    req: &DaemonRequest,
) -> Result<DaemonResponse, String> {
    let uid = current_euid();
    local_sock::check_socket_parent(sock_path, uid)
        .map_err(|e| format!("refusing daemon socket {}: {e}", sock_path.display()))?;
    let mut stream = UnixStream::connect(sock_path)
        .map_err(|e| format!("failed connecting to {}: {e}", sock_path.display()))?;
    verify_peer_uid(&stream, uid)
        .map_err(|e| format!("refusing daemon peer {}: {e}", sock_path.display()))?;
    let _ = stream.set_read_timeout(Some(Duration::from_secs(30)));
    let _ = stream.set_write_timeout(Some(Duration::from_secs(10)));

    let mut line =
        serde_json::to_string(req).map_err(|e| format!("failed encoding daemon request: {e}"))?;
    line.push('\n');
    stream
        .write_all(line.as_bytes())
        .and_then(|()| stream.flush())
        .map_err(|e| format!("failed writing daemon request: {e}"))?;

    let mut reader = BufReader::new(stream);
    let mut reply_line = String::new();
    let n = reader
        .read_line(&mut reply_line)
        .map_err(|e| format!("failed reading daemon response: {e}"))?;
    if n == 0 {
        return Err("glyph-appboxd closed connection without replying".to_owned());
    }
    serde_json::from_str(reply_line.trim())
        .map_err(|e| format!("invalid daemon response JSON: {e}"))
}

#[derive(Clone, Debug, Serialize)]
struct TrackedProc {
    pid: u32,
    argv: Vec<String>,
}

const MAX_DAEMON_REQ_BYTES: u64 = 64 * 1024;
const CLIENT_IO_TIMEOUT: Duration = Duration::from_secs(5);
const CTL_READ_TIMEOUT: Duration = Duration::from_secs(10);
const CTL_WRITE_TIMEOUT: Duration = Duration::from_secs(5);
const GRACEFUL_SHUTDOWN_WAIT: Duration = Duration::from_secs(3);

/// Exclusive non-blocking advisory lock on `<data_dir>/.appbox.lock` preventing two daemons
/// with different `--group` names from sharing the same RW overlay disk simultaneously.
struct DataDirLock {
    _file: std::fs::File,
}

impl DataDirLock {
    fn acquire(data_dir: &Path) -> Result<Self, String> {
        std::fs::create_dir_all(data_dir)
            .map_err(|e| format!("failed creating {}: {e}", data_dir.display()))?;
        let lock_path = data_dir.join(".appbox.lock");
        let file = std::fs::OpenOptions::new()
            .create(true)
            .read(true)
            .write(true)
            .truncate(false)
            .open(&lock_path)
            .map_err(|e| format!("failed opening lock {}: {e}", lock_path.display()))?;
        use std::os::fd::AsRawFd;
        // SAFETY: `file` is a valid open file descriptor for advisory `flock(2)`.
        let rc = unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) };
        if rc != 0 {
            return Err(format!(
                "another glyph-appboxd instance holds lock on {}",
                lock_path.display()
            ));
        }
        Ok(Self { _file: file })
    }
}

struct SupervisedVm {
    vm: VzVm,
    vm_cfg: LinuxVmConfig,
    ctl: Option<VzVsockStream>,
    relay: Option<VsockRemoteRelay>,
    _data_lock: DataDirLock,
    overlay_mounted: bool,
    paused_for_sleep: bool,
    boot_outcome: Option<String>,
    procs: Vec<TrackedProc>,
}

impl SupervisedVm {
    fn configure_ctl_timeouts(ctl: &VzVsockStream) {
        let _ = ctl.set_read_timeout(Some(CTL_READ_TIMEOUT));
        let _ = ctl.set_write_timeout(Some(CTL_WRITE_TIMEOUT));
    }

    /// Non-blockingly drain any queued async guest notifications (`ProcExit`, etc.) on `:5000`.
    fn drain_ctl_notifications(&mut self) {
        let Some(ctl) = self.ctl.as_mut() else {
            return;
        };
        while ctl.has_readable_data() {
            match read_message(ctl) {
                Ok(CtlMessage::ProcExit { pid, .. }) => {
                    self.procs.retain(|p| p.pid != pid);
                }
                Ok(CtlMessage::Pong { .. } | CtlMessage::OpenUri { .. }) => {}
                Ok(_) => break,
                Err(_) => {
                    self.ctl = None;
                    break;
                }
            }
        }
    }

    fn stop_clean(&mut self) {
        // 1. Ask guest to terminate apps, sync, unmount overlays, and power off cleanly.
        if let Some(mut ctl) = self.ctl.take() {
            let _ = ctl.set_write_timeout(Some(Duration::from_secs(2)));
            let _ = write_message(&mut ctl, &CtlMessage::Shutdown);
            let _ = ctl.shutdown_both();
        }
        // 2. Wait briefly for graceful guest poweroff before resorting to hard stop.
        let deadline = Instant::now() + GRACEFUL_SHUTDOWN_WAIT;
        while matches!(self.vm.state(), VmState::Running | VmState::Paused)
            && Instant::now() < deadline
        {
            for ev in self.vm.drain_events() {
                if matches!(ev, VmEvent::GuestStopped | VmEvent::StoppedWithError(_)) {
                    break;
                }
            }
            if !matches!(self.vm.state(), VmState::Running | VmState::Paused) {
                break;
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        if matches!(self.vm.state(), VmState::Running | VmState::Paused) {
            let _ = self.vm.stop();
        }
        // 3. Only after the VM has stopped (resetting guest vsock FDs), tear down the relay.
        let _ = self
            .vm
            .vsock_unlisten(glyph_appbox_ctl::REMOTE_STREAM_VSOCK_PORT);
        if let Some(mut relay) = self.relay.take() {
            relay.stop();
        }
        self.procs.clear();
        self.overlay_mounted = false;
    }
}

impl Drop for SupervisedVm {
    fn drop(&mut self) {
        self.stop_clean();
    }
}

struct DaemonState {
    cfg: AppBoxConfig,
    linux_vm: Option<SupervisedVm>,
}

impl DaemonState {
    fn build_linux_vm_config(&self) -> Result<LinuxVmConfig, String> {
        let kernel = self.cfg.resolved_kernel_path()?;
        if !kernel.is_file() {
            return Err(format!(
                "Linux kernel image not found at {} (place uncompressed ARM64 Image there)",
                kernel.display()
            ));
        }
        let rootfs = self.cfg.resolved_rootfs_path()?;
        let overlay = self.cfg.resolved_overlay_path()?;
        let machine_id_path = self.cfg.resolved_machine_id_path()?;
        let machine_id = load_or_create_machine_id(&machine_id_path)?;

        let mut vm_cfg = LinuxVmConfig::minimal(kernel, self.cfg.cmdline.clone());
        vm_cfg.initrd_path = self.cfg.initrd_path.clone();
        vm_cfg.cpu_count = self.cfg.cpu_count;
        vm_cfg.memory_bytes = self.cfg.memory_mib * 1024 * 1024;
        vm_cfg.machine_id = Some(machine_id);
        vm_cfg.enable_rosetta = self.cfg.enable_rosetta;
        if self.cfg.enable_rosetta {
            vm_cfg.rosetta_socket_path = Some("/run/rosettad/rosetta.sock".to_owned());
        }
        vm_cfg.enable_network_nat = self.cfg.enable_network_nat;
        vm_cfg.enable_sound_output = self.cfg.enable_sound_output;
        vm_cfg.enable_vsock = true;
        vm_cfg.enable_entropy = true;
        vm_cfg.enable_balloon = true;
        vm_cfg.label = Some(format!("glyph-appbox-{}", self.cfg.stage_group));

        if rootfs.is_file() {
            vm_cfg.disks.push(DiskConfig {
                path: rootfs,
                read_only: true,
                block_id: Some("rootfs".to_owned()),
            });
        }
        if overlay.is_file() {
            vm_cfg.disks.push(DiskConfig {
                path: overlay,
                read_only: false,
                block_id: Some("overlay".to_owned()),
            });
        }
        for s in &self.cfg.shares {
            if s.host_path.is_dir() {
                vm_cfg.shares.push(ShareConfig {
                    tag: s.tag.clone(),
                    host_path: s.host_path.clone(),
                    read_only: s.read_only,
                });
            }
        }
        Ok(vm_cfg)
    }

    fn ensure_linux_vm(&mut self, mount_overlay: bool) -> Result<&mut SupervisedVm, String> {
        if let Some(ref sup) = self.linux_vm {
            if sup.vm.state() == VmState::Running && sup.ctl.is_some() {
                return Ok(self.linux_vm.as_mut().expect("just checked Some"));
            }
        }
        // Stop and release any stale/crashed VM before opening disks for a replacement VM.
        if let Some(mut stale) = self.linux_vm.take() {
            stale.stop_clean();
        }

        let data_lock = DataDirLock::acquire(&self.cfg.resolved_data_dir()?)?;
        let vm_cfg = self.build_linux_vm_config()?;
        let vm =
            VzVm::create_linux(&vm_cfg).map_err(|e| format!("failed creating Linux VM: {e}"))?;

        let runtime_dir = runtime_socket_dir()?;
        let stage_sock = stage_control_socket(&self.cfg.stage_group)?;
        let notifier = Arc::new(ControlPortNotifier::new(stage_sock));
        let relay = VsockRemoteRelay::start(&vm, runtime_dir, notifier, None)?;

        let save_path = self.cfg.resolved_golden_save_path()?;
        let manifest_path = self.cfg.resolved_golden_manifest_path()?;
        let outcome = if mount_overlay {
            restore_or_cold_boot(&vm, &save_path, &manifest_path, &vm_cfg)
                .map_err(|e| format!("failed starting/restoring Linux VM: {e}"))?
        } else {
            vm.start()
                .map_err(|e| format!("failed cold-booting Linux VM for golden capture: {e}"))?;
            BootOutcome::ColdBoot {
                fallback_reason: Some("fresh golden capture".to_owned()),
            }
        };

        let outcome_str = match &outcome {
            BootOutcome::Restored => "restored".to_owned(),
            BootOutcome::ColdBoot { fallback_reason } => match fallback_reason {
                Some(r) => format!("cold_boot ({r})"),
                None => "cold_boot".to_owned(),
            },
        };

        let do_mount = mount_overlay && self.cfg.resolved_overlay_path()?.is_file();
        let mount_arg = do_mount.then_some(("/dev/vdb", "/mnt/overlay"));
        let (ctl, _ready) = connect_epoch_with_retry(
            &vm,
            vec!["remote_v2".to_owned()],
            mount_arg,
            Duration::from_secs(20),
        )?;
        SupervisedVm::configure_ctl_timeouts(&ctl);

        self.linux_vm = Some(SupervisedVm {
            vm,
            vm_cfg,
            ctl: Some(ctl),
            relay: Some(relay),
            _data_lock: data_lock,
            overlay_mounted: do_mount,
            paused_for_sleep: false,
            boot_outcome: Some(outcome_str),
            procs: Vec::new(),
        });
        Ok(self.linux_vm.as_mut().expect("just inserted"))
    }

    fn handle_request(&mut self, req: DaemonRequest, shutdown: &AtomicBool) -> DaemonResponse {
        match req {
            DaemonRequest::Ping => DaemonResponse::ok(serde_json::json!({
                "pong": true,
                "pid": std::process::id(),
                "group": self.cfg.stage_group,
            })),
            DaemonRequest::Status => {
                if let Some(sup) = self.linux_vm.as_mut() {
                    sup.drain_ctl_notifications();
                }
                let vm_info = self.linux_vm.as_ref().map(|s| {
                    serde_json::json!({
                        "state": format!("{:?}", s.vm.state()),
                        "save_restore_supported": s.vm.save_restore_supported(),
                        "overlay_mounted": s.overlay_mounted,
                        "boot_outcome": s.boot_outcome,
                        "active_relays": s.relay.as_ref().map_or(0, VsockRemoteRelay::active_sessions),
                        "tracked_procs": s.procs.len(),
                    })
                });
                DaemonResponse::ok(serde_json::json!({
                    "pid": std::process::id(),
                    "group": self.cfg.stage_group,
                    "linux_vm": vm_info,
                }))
            }
            DaemonRequest::Ps => {
                if let Some(sup) = self.linux_vm.as_mut() {
                    sup.drain_ctl_notifications();
                }
                let procs = self
                    .linux_vm
                    .as_ref()
                    .map_or_else(Vec::new, |s| s.procs.clone());
                DaemonResponse::ok(serde_json::json!({ "processes": procs }))
            }
            DaemonRequest::Run { argv, cwd, env } => {
                if argv.is_empty() {
                    return DaemonResponse::err("argv must not be empty");
                }
                let sup = match self.ensure_linux_vm(true) {
                    Ok(s) => s,
                    Err(e) => return DaemonResponse::err(e),
                };
                let Some(ctl) = sup.ctl.as_mut() else {
                    return DaemonResponse::err("VM control channel disconnected");
                };
                if let Err(e) = write_message(
                    ctl,
                    &CtlMessage::Exec {
                        argv: argv.clone(),
                        cwd,
                        env,
                    },
                ) {
                    sup.ctl = None;
                    return DaemonResponse::err(format!("failed sending Exec: {e}"));
                }
                match read_exec_reply(ctl, &mut sup.procs) {
                    Ok(pid) => {
                        sup.procs.push(TrackedProc { pid, argv });
                        DaemonResponse::ok(serde_json::json!({ "pid": pid }))
                    }
                    Err(ExecReplyError::Guest(message)) => DaemonResponse::err(message),
                    Err(ExecReplyError::Transport(message)) => {
                        // Drop potentially desynced control stream; next Run re-establishes epoch.
                        sup.ctl = None;
                        DaemonResponse::err(message)
                    }
                }
            }
            DaemonRequest::StopVm => {
                if let Some(mut sup) = self.linux_vm.take() {
                    sup.stop_clean();
                }
                DaemonResponse::ok(serde_json::json!({ "stopped": true }))
            }
            DaemonRequest::SaveGolden => {
                // Boot a clean pre-overlay VM if none is running; refuse if overlay already mounted.
                if self.linux_vm.is_none() {
                    if let Err(e) = self.ensure_linux_vm(false) {
                        return DaemonResponse::err(e);
                    }
                }
                let rootfs = match self.cfg.resolved_rootfs_path() {
                    Ok(p) => p,
                    Err(e) => return DaemonResponse::err(e),
                };
                let save_path = match self.cfg.resolved_golden_save_path() {
                    Ok(p) => p,
                    Err(e) => return DaemonResponse::err(e),
                };
                let manifest_path = match self.cfg.resolved_golden_manifest_path() {
                    Ok(p) => p,
                    Err(e) => return DaemonResponse::err(e),
                };
                let sup = self.linux_vm.as_mut().expect("just ensured Some");
                let manifest = match CheckpointManifest::for_linux_golden(
                    &sup.vm_cfg,
                    &rootfs,
                    "/dev/vdb",
                    "/mnt/overlay",
                ) {
                    Ok(m) => m,
                    Err(e) => return DaemonResponse::err(e),
                };
                if let Err(e) =
                    validate_save_preconditions(&sup.vm_cfg, sup.overlay_mounted, &manifest.mode)
                {
                    return DaemonResponse::err(e);
                }
                if let Err(e) = sup.vm.pause() {
                    return DaemonResponse::err(format!("pause before golden save failed: {e}"));
                }
                let save_res = sup
                    .vm
                    .save_state(&save_path)
                    .map_err(|e| format!("save_state failed: {e}"))
                    .and_then(|()| manifest.save_to(&manifest_path));
                let resume_res = sup
                    .vm
                    .resume()
                    .map_err(|e| format!("resume after golden save failed: {e}"));
                let reply = match (save_res, resume_res) {
                    (Ok(()), Ok(())) => DaemonResponse::ok(serde_json::json!({
                        "saved": save_path.display().to_string()
                    })),
                    (Err(e), _) | (Ok(()), Err(e)) => DaemonResponse::err(e),
                };
                // Stop the pre-overlay golden VM so the next `Run` restores cleanly with overlay mounted.
                if let Some(mut golden) = self.linux_vm.take() {
                    golden.stop_clean();
                }
                reply
            }
            DaemonRequest::Shutdown => {
                if let Some(mut sup) = self.linux_vm.take() {
                    sup.stop_clean();
                }
                shutdown.store(true, Ordering::Release);
                DaemonResponse::ok(serde_json::json!({ "shutting_down": true }))
            }
        }
    }
}

/// Run the single-instance `glyph-appboxd` daemon loop until [`DaemonRequest::Shutdown`].
pub fn run_daemon(cfg: AppBoxConfig) -> Result<(), String> {
    let sock_path = daemon_socket_path(&cfg.stage_group)?;
    let mut bound = BoundSocket::bind_private(&sock_path, BindOptions::default())
        .map_err(|e| format!("failed binding daemon socket {}: {e}", sock_path.display()))?;
    let listener = bound
        .take_listener()
        .ok_or_else(|| "bound daemon socket missing listener".to_owned())?;
    listener
        .set_nonblocking(true)
        .map_err(|e| format!("failed setting daemon listener nonblocking: {e}"))?;

    let expected_uid = current_euid();
    let shutdown = Arc::new(AtomicBool::new(false));
    let idle_balloon_bytes = cfg.idle_balloon_mib * 1024 * 1024;
    let state = Arc::new(Mutex::new(DaemonState {
        cfg,
        linux_vm: None,
    }));

    // Optional headless IOKit power monitor (macOS only; silently skipped off macOS).
    let power_monitor = PowerMonitor::new().ok();

    eprintln!(
        "glyph-appboxd: listening on {} (pid {})",
        sock_path.display(),
        std::process::id()
    );

    while !shutdown.load(Ordering::Acquire) {
        if let Some(ref monitor) = power_monitor {
            for ev in monitor.drain_events() {
                let mut st = state
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                if let Some(sup) = st.linux_vm.as_mut() {
                    let action = handle_power_event(
                        ev,
                        Some(&sup.vm),
                        monitor,
                        &mut sup.paused_for_sleep,
                        idle_balloon_bytes,
                    );
                    if action == PowerAction::ResumedNeedEpochResync {
                        if let Ok((ctl, _)) = connect_epoch_with_retry(
                            &sup.vm,
                            vec!["remote_v2".to_owned()],
                            None,
                            Duration::from_secs(5),
                        ) {
                            SupervisedVm::configure_ctl_timeouts(&ctl);
                            sup.ctl = Some(ctl);
                        }
                    }
                } else {
                    let mut dummy = false;
                    let _ = handle_power_event(ev, None, monitor, &mut dummy, idle_balloon_bytes);
                }
            }
        }

        // Drain VM lifecycle events so crashed/stopped guests don't accumulate unread events.
        {
            let mut st = state
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            let mut stopped = false;
            if let Some(sup) = st.linux_vm.as_mut() {
                for ev in sup.vm.drain_events() {
                    if matches!(ev, VmEvent::GuestStopped | VmEvent::StoppedWithError(_)) {
                        eprintln!("glyph-appboxd: Linux VM event: {ev:?}");
                        stopped = true;
                    }
                }
            }
            if stopped {
                if let Some(mut old) = st.linux_vm.take() {
                    old.stop_clean();
                }
            }
        }

        match listener.accept() {
            Ok((stream, _)) => {
                let _ = stream.set_nonblocking(false);
                if verify_peer_uid(&stream, expected_uid).is_err() {
                    continue;
                }
                handle_client_stream(stream, &state, &shutdown);
            }
            Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                let mut pfd = libc::pollfd {
                    fd: std::os::fd::AsRawFd::as_raw_fd(&listener),
                    events: libc::POLLIN,
                    revents: 0,
                };
                // SAFETY: `pfd` references one valid open listener FD.
                let _ = unsafe { libc::poll(&raw mut pfd, 1, 250) };
            }
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(e) => {
                eprintln!("glyph-appboxd: transient daemon accept error: {e}");
                std::thread::sleep(Duration::from_millis(50));
            }
        }
    }

    if let Ok(mut st) = state.lock() {
        if let Some(mut sup) = st.linux_vm.take() {
            sup.stop_clean();
        }
    }
    drop(bound);
    Ok(())
}

/// Read replies on `:5000` until [`CtlMessage::ExecReply`] or [`CtlMessage::Error`], folding
/// asynchronous guest notifications ([`CtlMessage::ProcExit`], [`CtlMessage::Pong`],
/// [`CtlMessage::OpenUri`]) instead of failing when a previous child exited between commands.
#[derive(Debug)]
enum ExecReplyError {
    Guest(String),
    Transport(String),
}

fn read_exec_reply<R: std::io::Read>(
    ctl: &mut R,
    procs: &mut Vec<TrackedProc>,
) -> Result<u32, ExecReplyError> {
    loop {
        match read_message(ctl) {
            Ok(CtlMessage::ExecReply { pid }) => return Ok(pid),
            Ok(CtlMessage::ProcExit { pid, .. }) => {
                procs.retain(|p| p.pid != pid);
            }
            Ok(CtlMessage::Pong { .. } | CtlMessage::OpenUri { .. }) => {}
            Ok(CtlMessage::Error { message }) => return Err(ExecReplyError::Guest(message)),
            Ok(other) => {
                return Err(ExecReplyError::Transport(format!(
                    "unexpected Exec reply: {other:?}"
                )))
            }
            Err(e) => {
                return Err(ExecReplyError::Transport(format!(
                    "failed reading Exec reply: {e}"
                )))
            }
        }
    }
}

fn handle_client_stream(
    mut stream: UnixStream,
    state: &Arc<Mutex<DaemonState>>,
    shutdown: &AtomicBool,
) {
    let _ = stream.set_read_timeout(Some(CLIENT_IO_TIMEOUT));
    let _ = stream.set_write_timeout(Some(CLIENT_IO_TIMEOUT));
    let Ok(read_clone) = stream.try_clone() else {
        return;
    };
    let mut reader = BufReader::new(read_clone.take(MAX_DAEMON_REQ_BYTES + 1));
    let mut line = String::new();
    let Ok(n) = reader.read_line(&mut line) else {
        return;
    };
    if n == 0 {
        return;
    }
    if (n as u64) > MAX_DAEMON_REQ_BYTES {
        let resp = DaemonResponse::err("daemon request exceeds 64 KiB limit");
        if let Ok(mut out) = serde_json::to_string(&resp) {
            out.push('\n');
            let _ = stream.write_all(out.as_bytes());
            let _ = stream.flush();
        }
        return;
    }
    let resp = match serde_json::from_str::<DaemonRequest>(line.trim()) {
        Ok(req) => {
            let mut st = state
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            st.handle_request(req, shutdown)
        }
        Err(e) => DaemonResponse::err(format!("invalid daemon request: {e}")),
    };
    if let Ok(mut out) = serde_json::to_string(&resp) {
        out.push('\n');
        let _ = stream.write_all(out.as_bytes());
        let _ = stream.flush();
    }
}

#[cfg(test)]
mod tests {
    use std::thread;
    use std::time::Instant;

    use super::*;

    #[test]
    fn daemon_ping_and_shutdown_roundtrip_over_private_socket() {
        let group = format!("ut-{}", std::process::id());
        let cfg = AppBoxConfig {
            stage_group: group.clone(),
            ..AppBoxConfig::default()
        };
        let sock_path = daemon_socket_path(&group).expect("daemon socket path");

        let server = thread::spawn(move || run_daemon(cfg));

        // Wait until daemon socket appears (bounded by 3s).
        let deadline = Instant::now() + Duration::from_secs(3);
        while !sock_path.exists() && Instant::now() < deadline {
            thread::sleep(Duration::from_millis(10));
        }

        let ping = send_daemon_request(&group, &DaemonRequest::Ping).expect("Ping");
        assert!(ping.ok);

        let status = send_daemon_request(&group, &DaemonRequest::Status).expect("Status");
        assert!(status.ok);

        let ps = send_daemon_request(&group, &DaemonRequest::Ps).expect("Ps");
        assert!(ps.ok);

        let down = send_daemon_request(&group, &DaemonRequest::Shutdown).expect("Shutdown");
        assert!(down.ok);

        server
            .join()
            .expect("daemon thread")
            .expect("daemon clean exit");
    }

    #[test]
    fn read_exec_reply_prunes_interleaved_proc_exit_before_returning_pid() {
        let (mut guest, mut host) = UnixStream::pair().expect("unix pair");
        write_message(&mut guest, &CtlMessage::ProcExit { pid: 101, code: 0 }).unwrap();
        write_message(&mut guest, &CtlMessage::ExecReply { pid: 202 }).unwrap();
        let mut procs = vec![
            TrackedProc {
                pid: 101,
                argv: vec!["old".to_owned()],
            },
            TrackedProc {
                pid: 102,
                argv: vec!["still-running".to_owned()],
            },
        ];
        let pid = read_exec_reply(&mut host, &mut procs).expect("ExecReply");
        assert_eq!(pid, 202);
        assert_eq!(procs.len(), 1);
        assert_eq!(procs[0].pid, 102);
    }

    #[test]
    fn handle_client_stream_rejects_oversized_request_without_blocking() {
        let (mut client, server_side) = UnixStream::pair().expect("unix pair");
        let state = Arc::new(Mutex::new(DaemonState {
            cfg: AppBoxConfig::default(),
            linux_vm: None,
        }));
        let shutdown = Arc::new(AtomicBool::new(false));
        let st_bg = Arc::clone(&state);
        let sh_bg = Arc::clone(&shutdown);
        let h = thread::spawn(move || handle_client_stream(server_side, &st_bg, &sh_bg));

        let giant = format!("{}\n", "x".repeat((MAX_DAEMON_REQ_BYTES as usize) + 128));
        client.write_all(giant.as_bytes()).unwrap();
        let mut reply = String::new();
        BufReader::new(client).read_line(&mut reply).unwrap();
        let parsed: DaemonResponse = serde_json::from_str(reply.trim()).unwrap();
        assert!(!parsed.ok);
        h.join().unwrap();
    }
}
