//! Zero-idle supervisor (`g3d-desk serve`) and ephemeral worker process dispatch (`g3d-desk worker`).
//!
//! Event-driven lifecycle (zero polling timers):
//! - Cold-boot & `agent-busd` restart recovery wait on `<bus_dir>/data.sock` via
//!   [`local_sock::SocketWatcher`] (`inotify` on Linux, `kqueue` on macOS).
//! - Graceful `SIGTERM` / `SIGINT` installs an async-signal-safe [`SelfPipe`] handler that wakes
//!   every active `SocketWatcher` and `DataSockListener::accept_or_stop`, signals running child
//!   workers cleanly, reaps every child (zero zombies), and exits `0`.

use std::collections::HashMap;
use std::os::fd::{AsFd, AsRawFd, FromRawFd, OwnedFd, RawFd};
use std::os::unix::net::UnixStream;
use std::os::unix::process::CommandExt as _;
use std::path::{Path, PathBuf};
use std::process::{Child, Command};
use std::sync::atomic::{AtomicBool, AtomicI32, AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::thread;

#[cfg(target_os = "linux")]
use glyph_media::CAP_DESK_VIRTUAL;
use glyph_media::{create_media_encoder, CAP_DESK_RT, CAP_DESK_SCREEN, CAP_DESK_SNAPSHOT};
use local_sock::{recv_with_fds, send_with_fds, SelfPipe, SocketWatcher, WatchEvent, WatchWake};

use crate::data_sock::{AcceptError, DataSockListener};
#[cfg(target_os = "linux")]
use crate::session::MultiMonitorWorkerConfig;
use crate::session::{
    run_desk_session, spawn_test_pattern_producer, DeskSessionConfig, FrameMailbox, NullInputSink,
};
use crate::{hostname_short, rt_session, snapshot_cmd, CodecArg, WorkerMode};

/// Shared supervisor options passed to listener threads and spawned workers.
#[derive(Clone)]
pub(crate) struct ServeOpts {
    pub(crate) data_sock: PathBuf,
    pub(crate) codec: CodecArg,
    pub(crate) fps: u16,
    pub(crate) bitrate_kbps: u32,
    pub(crate) min_bitrate_kbps: u32,
    pub(crate) max_bitrate_kbps: u32,
    pub(crate) test_pattern: bool,
    pub(crate) audio_test_tone: bool,
}

/// Process-wide write FD written by the async-signal-safe `SIGTERM`/`SIGINT` handler.
static SIG_PIPE_WRITE_FD: AtomicI32 = AtomicI32::new(-1);

extern "C" fn handle_termination_signal(_sig: libc::c_int) {
    let fd = SIG_PIPE_WRITE_FD.load(Ordering::Relaxed);
    if fd >= 0 {
        let byte: u8 = 1;
        // SAFETY: `libc::write` is async-signal-safe (POSIX.1-2008); `fd` is an open
        // `O_NONBLOCK` self-pipe write descriptor for the lifetime of `SignalGuard`.
        let _ = unsafe { libc::write(fd, (&raw const byte).cast(), 1) };
    }
}

/// Coordinated shutdown state for `g3d-desk serve`: wakes `DataSockListener::accept_or_stop`,
/// `DataSockListener::register_or_stop`, all registered [`SocketWatcher`] handles, and tracks
/// active ephemeral worker PIDs so `SIGTERM`/`SIGINT` drains cleanly with zero zombies.
pub(crate) struct StopSignal {
    stopped: AtomicBool,
    pipe: SelfPipe,
    next_wake_id: AtomicU64,
    wakes: Mutex<HashMap<u64, WatchWake>>,
    active_workers: Mutex<Vec<u32>>,
    active_reapers: (Mutex<usize>, Condvar),
}

impl StopSignal {
    pub(crate) fn new() -> Result<Arc<Self>, String> {
        let pipe = SelfPipe::new().map_err(|e| format!("create supervisor stop pipe: {e}"))?;
        Ok(Arc::new(Self {
            stopped: AtomicBool::new(false),
            pipe,
            next_wake_id: AtomicU64::new(1),
            wakes: Mutex::new(HashMap::new()),
            active_workers: Mutex::new(Vec::new()),
            active_reapers: (Mutex::new(0), Condvar::new()),
        }))
    }

    pub(crate) fn is_stopped(&self) -> bool {
        self.stopped.load(Ordering::Acquire)
    }

    pub(crate) fn stop_fd(&self) -> RawFd {
        self.pipe.read_fd()
    }

    /// Trigger graceful supervisor shutdown: unblock all accept/watch waits and send `SIGTERM`
    /// to any currently running ephemeral worker child PIDs.
    pub(crate) fn trigger(&self) {
        if self.stopped.swap(true, Ordering::AcqRel) {
            return;
        }
        self.pipe.signal();
        let wakes: Vec<WatchWake> = {
            let guard = self.wakes.lock().unwrap_or_else(|e| e.into_inner());
            guard.values().cloned().collect()
        };
        for w in wakes {
            w.trigger();
        }
        let pids: Vec<u32> = {
            let guard = self
                .active_workers
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            guard.clone()
        };
        for pid in pids {
            if let Ok(raw) = libc::pid_t::try_from(pid) {
                if raw > 0 {
                    // SAFETY: sending `SIGTERM` exclusively to our own tracked worker child PID.
                    let _ = unsafe { libc::kill(raw, libc::SIGTERM) };
                }
            }
        }
    }

    fn register_wake(self: &Arc<Self>, wake: WatchWake) -> WakeRegistration {
        let id = self.next_wake_id.fetch_add(1, Ordering::Relaxed);
        {
            let mut guard = self.wakes.lock().unwrap_or_else(|e| e.into_inner());
            guard.insert(id, wake.clone());
        }
        if self.is_stopped() {
            wake.trigger();
        }
        WakeRegistration {
            stop: Arc::clone(self),
            id,
        }
    }

    fn track_worker_pid(&self, pid: u32) {
        let mut guard = self
            .active_workers
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        guard.push(pid);
        let already_stopped = self.is_stopped();
        drop(guard);
        if already_stopped {
            if let Ok(raw) = libc::pid_t::try_from(pid) {
                if raw > 0 {
                    // SAFETY: worker was spawned concurrently with shutdown; signal owned child PID.
                    let _ = unsafe { libc::kill(raw, libc::SIGTERM) };
                }
            }
        }
    }

    fn untrack_worker_pid(&self, pid: u32) {
        let mut guard = self
            .active_workers
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        if let Some(pos) = guard.iter().position(|&p| p == pid) {
            guard.swap_remove(pos);
        }
    }

    fn enter_reaper(self: &Arc<Self>) -> ReaperSlot {
        let (m, _) = &self.active_reapers;
        *m.lock().unwrap_or_else(|e| e.into_inner()) += 1;
        ReaperSlot {
            stop: Arc::clone(self),
        }
    }

    fn wait_all_reapers(&self) {
        let (m, cv) = &self.active_reapers;
        let mut count = m.lock().unwrap_or_else(|e| e.into_inner());
        while *count > 0 {
            count = cv.wait(count).unwrap_or_else(|e| e.into_inner());
        }
    }
}

struct WakeRegistration {
    stop: Arc<StopSignal>,
    id: u64,
}

impl Drop for WakeRegistration {
    fn drop(&mut self) {
        let mut guard = self.stop.wakes.lock().unwrap_or_else(|e| e.into_inner());
        guard.remove(&self.id);
    }
}

struct ReaperSlot {
    stop: Arc<StopSignal>,
}

impl Drop for ReaperSlot {
    fn drop(&mut self) {
        let (m, cv) = &self.stop.active_reapers;
        let mut count = m.lock().unwrap_or_else(|e| e.into_inner());
        *count = count.saturating_sub(1);
        if *count == 0 {
            cv.notify_all();
        }
    }
}

/// RAII guard installing `SIGTERM`/`SIGINT` handlers wired to `StopSignal` via an async-signal-safe
/// self-pipe and restoring default disposition on drop.
struct SignalGuard {
    done_pipe: Arc<SelfPipe>,
    join: Option<thread::JoinHandle<()>>,
}

impl SignalGuard {
    fn install(stop: Arc<StopSignal>) -> Result<Self, String> {
        let sig_pipe = Arc::new(SelfPipe::new().map_err(|e| format!("create signal pipe: {e}"))?);
        let done_pipe = Arc::new(SelfPipe::new().map_err(|e| format!("create done pipe: {e}"))?);
        SIG_PIPE_WRITE_FD.store(sig_pipe.write_fd(), Ordering::Release);

        // SAFETY: `handle_termination_signal` is strictly async-signal-safe (`AtomicI32::load` +
        // `libc::write` to an `O_NONBLOCK` pipe) and `sa` is zero-initialized before setting
        // `sa_sigaction` and `SA_RESTART`.
        unsafe {
            let mut sa: libc::sigaction = std::mem::zeroed();
            sa.sa_sigaction = handle_termination_signal as *const () as usize;
            libc::sigemptyset(&raw mut sa.sa_mask);
            sa.sa_flags = libc::SA_RESTART;
            let _ = libc::sigaction(libc::SIGTERM, &raw const sa, std::ptr::null_mut());
            let _ = libc::sigaction(libc::SIGINT, &raw const sa, std::ptr::null_mut());
        }

        let bg_sig = Arc::clone(&sig_pipe);
        let bg_done = Arc::clone(&done_pipe);
        let join = thread::Builder::new()
            .name("g3d-desk-sigwait".to_owned())
            .spawn(move || {
                let mut fds = [
                    libc::pollfd {
                        fd: bg_sig.read_fd(),
                        events: libc::POLLIN,
                        revents: 0,
                    },
                    libc::pollfd {
                        fd: bg_done.read_fd(),
                        events: libc::POLLIN,
                        revents: 0,
                    },
                ];
                loop {
                    // SAFETY: `fds` holds two open pipe read descriptors.
                    let rc = unsafe { libc::poll(fds.as_mut_ptr(), 2, -1) };
                    if rc < 0 {
                        if std::io::Error::last_os_error().kind() == std::io::ErrorKind::Interrupted
                        {
                            continue;
                        }
                        break;
                    }
                    if (fds[1].revents & libc::POLLIN) != 0 {
                        bg_done.drain();
                        break;
                    }
                    if (fds[0].revents & libc::POLLIN) != 0 {
                        bg_sig.drain();
                        log::info!(
                            "g3d-desk serve: received termination signal; draining listeners and active workers"
                        );
                        stop.trigger();
                        break;
                    }
                }
            })
            .map_err(|e| format!("spawn signal waiter thread: {e}"))?;

        Ok(Self {
            done_pipe,
            join: Some(join),
        })
    }
}

impl Drop for SignalGuard {
    fn drop(&mut self) {
        // Restore default handlers BEFORE invalidating `SIG_PIPE_WRITE_FD` and closing `sig_pipe`.
        // SAFETY: restoring `SIG_DFL` for `SIGTERM`/`SIGINT`.
        unsafe {
            let mut sa: libc::sigaction = std::mem::zeroed();
            sa.sa_sigaction = libc::SIG_DFL;
            libc::sigemptyset(&raw mut sa.sa_mask);
            let _ = libc::sigaction(libc::SIGTERM, &raw const sa, std::ptr::null_mut());
            let _ = libc::sigaction(libc::SIGINT, &raw const sa, std::ptr::null_mut());
        }
        SIG_PIPE_WRITE_FD.store(-1, Ordering::Release);
        self.done_pipe.signal();
        if let Some(j) = self.join.take() {
            let _ = j.join();
        }
    }
}

/// Register `capability` on `sock_path`, waiting strictly via [`SocketWatcher`] (`inotify` /
/// `kqueue`, zero polling timers) whenever `data.sock` does not exist yet (cold boot) or while
/// `agent-busd` is restarting. Returns `Ok(None)` immediately when `stop` triggers.
pub(crate) fn register_with_watch(
    sock_path: &Path,
    capability: &str,
    modes: &[&str],
    paired_control: bool,
    max_channels: usize,
    stop: &Arc<StopSignal>,
) -> Result<Option<DataSockListener>, String> {
    let (mut watcher, wake) = SocketWatcher::new(sock_path.to_path_buf(), None)
        .map_err(|e| format!("init fs_watch for {}: {e}", sock_path.display()))?;
    let _reg = stop.register_wake(wake);
    let mut logged_wait = false;

    loop {
        if stop.is_stopped() {
            return Ok(None);
        }
        // Arm OS filesystem watch BEFORE connecting so a concurrent `agent-busd` bind is never missed.
        watcher.arm();
        match DataSockListener::register_or_stop(
            sock_path,
            capability,
            modes,
            paired_control,
            max_channels,
            Some(stop.stop_fd()),
        ) {
            Ok(Some(listener)) => return Ok(Some(listener)),
            Ok(None) => return Ok(None),
            Err(err) => {
                if stop.is_stopped() {
                    return Ok(None);
                }
                if !logged_wait {
                    log::info!(
                        "g3d-desk: waiting via fs_watch for {} ({capability}: {err})",
                        sock_path.display()
                    );
                    logged_wait = true;
                }
                match watcher.wait() {
                    WatchEvent::Changed => {}
                    WatchEvent::Woken | WatchEvent::Closed => {
                        if stop.is_stopped() {
                            return Ok(None);
                        }
                    }
                }
            }
        }
    }
}

struct CapabilitySpec {
    capability: String,
    modes: &'static [&'static str],
    paired_control: bool,
    max_channels: usize,
    mode: WorkerMode,
}

/// Run the zero-idle `g3d-desk serve` supervisor until `SIGTERM` / `SIGINT`.
///
/// Cold-boot safe: starts immediately even if `<bus_dir>/data.sock` does not exist yet, and
/// registers every capability the instant `agent-busd` creates `data.sock` (zero polling).
///
/// # Errors
/// Returns an error if installing signal/stop pipes fails.
pub(crate) fn run_serve(opts: ServeOpts, custom_capability: Option<&str>) -> Result<(), String> {
    let stop = StopSignal::new()?;
    let _sig_guard = SignalGuard::install(Arc::clone(&stop))?;

    let mut specs = Vec::new();
    if let Some(cap) = custom_capability {
        specs.push(CapabilitySpec {
            capability: cap.to_owned(),
            modes: &["latest_wins"],
            paired_control: true,
            max_channels: 4,
            mode: WorkerMode::Screen,
        });
    } else {
        specs.push(CapabilitySpec {
            capability: CAP_DESK_SCREEN.to_owned(),
            modes: &["latest_wins"],
            paired_control: true,
            max_channels: 4,
            mode: WorkerMode::Screen,
        });
        #[cfg(target_os = "linux")]
        specs.push(CapabilitySpec {
            capability: CAP_DESK_VIRTUAL.to_owned(),
            modes: &["latest_wins"],
            paired_control: true,
            max_channels: 4,
            mode: WorkerMode::Virtual,
        });
        specs.push(CapabilitySpec {
            capability: CAP_DESK_RT.to_owned(),
            modes: &["datagram"],
            paired_control: true,
            max_channels: 4,
            mode: WorkerMode::Rt,
        });
        specs.push(CapabilitySpec {
            capability: CAP_DESK_SNAPSHOT.to_owned(),
            modes: &["reliable_stream"],
            paired_control: false,
            max_channels: 4,
            mode: WorkerMode::Snapshot,
        });
    }

    let handles: Vec<_> = specs
        .into_iter()
        .map(|spec| spawn_accept_thread(spec, opts.clone(), Arc::clone(&stop)))
        .collect();

    for h in handles {
        let _ = h.join();
    }
    stop.wait_all_reapers();
    log::info!("g3d-desk serve: exited cleanly (0 active workers, 0 MiB VRAM)");
    Ok(())
}

fn spawn_accept_thread(
    spec: CapabilitySpec,
    opts: ServeOpts,
    stop: Arc<StopSignal>,
) -> thread::JoinHandle<()> {
    thread::Builder::new()
        .name(format!("g3d-desk-accept-{}", spec.mode.as_str()))
        .spawn(move || {
            let cap_name = spec.capability;
            while !stop.is_stopped() {
                let mut listener = match register_with_watch(
                    &opts.data_sock,
                    &cap_name,
                    spec.modes,
                    spec.paired_control,
                    spec.max_channels,
                    &stop,
                ) {
                    Ok(Some(l)) => {
                        log::info!("g3d-desk serve: listening on {cap_name} (0 MiB VRAM idle)");
                        l
                    }
                    Ok(None) => break,
                    Err(err) => {
                        log::warn!("g3d-desk: watcher setup failed for {cap_name}: {err}");
                        break;
                    }
                };

                loop {
                    if stop.is_stopped() {
                        break;
                    }
                    match listener.accept_or_stop(stop.stop_fd()) {
                        Ok(Some((notice, fds))) => {
                            log::info!(
                                "g3d-desk: accepted {cap_name} from caller={} (mode={}, channel={})",
                                notice.caller,
                                notice.mode,
                                notice.channel_id
                            );
                            let opts_c = opts.clone();
                            let caller = notice.caller;
                            let stop_c = Arc::clone(&stop);
                            let mode = spec.mode;
                            let slot = stop.enter_reaper();
                            if thread::Builder::new()
                                .name(format!("g3d-desk-reap-{}", mode.as_str()))
                                .spawn(move || {
                                    let _slot = slot;
                                    if let Err(err) =
                                        spawn_ephemeral_worker(mode, &caller, fds, &opts_c, &stop_c)
                                    {
                                        log::warn!(
                                            "g3d-desk: worker ({}) failed: {err}",
                                            mode.as_str()
                                        );
                                    }
                                })
                                .is_err()
                            {
                                log::warn!("g3d-desk: failed spawning worker reaper thread");
                            }
                        }
                        Ok(None) => break,
                        Err(AcceptError::BadDelivery(err)) => {
                            // Single malformed delivery must NEVER kill the capability listener (D7).
                            log::warn!(
                                "g3d-desk: ignoring malformed delivery on {cap_name}: {err}"
                            );
                        }
                        Err(AcceptError::BusClosed(err)) => {
                            if !stop.is_stopped() {
                                log::warn!(
                                    "g3d-desk: listener {cap_name} lost bus ({err}); waiting via fs_watch to re-register"
                                );
                            }
                            break;
                        }
                    }
                }
            }
        })
        .expect("spawn accept thread")
}

/// Resolve the supervisor executable safely even after an in-place binary replacement (D8).
fn resolve_self_exe() -> Result<PathBuf, String> {
    #[cfg(target_os = "linux")]
    {
        let proc_exe = PathBuf::from("/proc/self/exe");
        if proc_exe.exists() {
            return Ok(proc_exe);
        }
    }
    std::env::current_exe().map_err(|e| format!("current_exe: {e}"))
}

/// RAII child reaper guaranteeing zero zombie workers on any IPC/spawn error path (D12).
struct ChildReaper {
    child: Option<Child>,
    pid: u32,
    stop: Arc<StopSignal>,
}

impl ChildReaper {
    fn new(child: Child, stop: Arc<StopSignal>) -> Self {
        let pid = child.id();
        stop.track_worker_pid(pid);
        Self {
            child: Some(child),
            pid,
            stop,
        }
    }

    fn wait_clean(mut self) -> std::io::Result<std::process::ExitStatus> {
        let res = self.child.take().expect("child present").wait();
        self.stop.untrack_worker_pid(self.pid);
        res
    }
}

impl Drop for ChildReaper {
    fn drop(&mut self) {
        if let Some(mut c) = self.child.take() {
            let _ = c.kill();
            let _ = c.wait();
            self.stop.untrack_worker_pid(self.pid);
        }
    }
}

/// Spawn `g3d-desk worker` as a separate child process, hand over the accepted `data.sock` FDs
/// over an anonymous kernel `UnixStream::pair()` (zero `/tmp` paths, zero chmod race, zero
/// zombies — D12), and wait for it to exit so its GPU VRAM drops to `0 MiB`.
fn spawn_ephemeral_worker(
    mode: WorkerMode,
    caller: &str,
    fds: Vec<OwnedFd>,
    opts: &ServeOpts,
    stop: &Arc<StopSignal>,
) -> Result<(), String> {
    let exe = resolve_self_exe()?;
    let (parent_ipc, child_ipc) =
        UnixStream::pair().map_err(|e| format!("create worker socketpair: {e}"))?;
    let child_raw_fd = child_ipc.as_raw_fd();

    let mut cmd = Command::new(&exe);
    cmd.arg("worker")
        .arg("--mode")
        .arg(mode.as_str())
        .arg("--ipc-fd")
        .arg(child_raw_fd.to_string())
        .arg("--data-sock")
        .arg(&opts.data_sock)
        .arg("--caller")
        .arg(caller)
        .arg("--codec")
        .arg(opts.codec.as_str())
        .arg("--fps")
        .arg(opts.fps.to_string())
        .arg("--bitrate-kbps")
        .arg(opts.bitrate_kbps.to_string())
        .arg("--min-bitrate-kbps")
        .arg(opts.min_bitrate_kbps.to_string())
        .arg("--max-bitrate-kbps")
        .arg(opts.max_bitrate_kbps.to_string());
    if opts.test_pattern {
        cmd.arg("--test-pattern");
    }
    if opts.audio_test_tone {
        cmd.arg("--audio-test-tone");
    }

    // SAFETY: clears `FD_CLOEXEC` exclusively on `child_raw_fd` inside the forked child prior to
    // `exec` using async-signal-safe `fcntl(2)`.
    unsafe {
        cmd.pre_exec(move || {
            let flags = libc::fcntl(child_raw_fd, libc::F_GETFD);
            if flags < 0 {
                return Err(std::io::Error::last_os_error());
            }
            if libc::fcntl(child_raw_fd, libc::F_SETFD, flags & !libc::FD_CLOEXEC) < 0 {
                return Err(std::io::Error::last_os_error());
            }
            Ok(())
        });
    }

    let spawned = cmd
        .spawn()
        .map_err(|e| format!("spawn worker {}: {e}", exe.display()))?;
    let child = ChildReaper::new(spawned, Arc::clone(stop));
    drop(child_ipc);

    let borrowed: Vec<_> = fds.iter().map(AsFd::as_fd).collect();
    send_with_fds(&parent_ipc, b"G3DW", &borrowed)
        .map_err(|e| format!("pass {} FDs to worker: {e}", borrowed.len()))?;
    drop(fds);
    drop(parent_ipc);

    let status = child
        .wait_clean()
        .map_err(|e| format!("wait worker: {e}"))?;
    log::info!(
        "g3d-desk: worker ({}, caller={caller}) exited with {status} (VRAM reclaimed)",
        mode.as_str()
    );
    Ok(())
}

/// Entrypoint for ephemeral `g3d-desk worker` child processes.
///
/// # Errors
/// Returns an error on IPC handoff failure or worker session failure.
pub(crate) fn run_worker(
    mode: WorkerMode,
    ipc_fd: i32,
    caller: &str,
    opts: ServeOpts,
) -> Result<(), String> {
    if ipc_fd < 3 {
        return Err(format!("invalid inherited worker ipc_fd {ipc_fd}"));
    }
    // SAFETY: `ipc_fd` is the anonymous `UnixStream::pair()` descriptor explicitly inherited from
    // `spawn_ephemeral_worker` for this one-shot FD handoff.
    let ipc = unsafe { UnixStream::from_raw_fd(ipc_fd) };
    let mut magic = [0u8; 16];
    let (n, fds) =
        recv_with_fds(&ipc, &mut magic, 4).map_err(|e| format!("worker recv FDs: {e}"))?;
    if n == 0 || &magic[..n] != b"G3DW" {
        return Err("worker received invalid IPC handshake".to_owned());
    }
    drop(ipc);

    match mode {
        WorkerMode::Snapshot => {
            let mut it = fds.into_iter();
            let stream_fd = it
                .next()
                .ok_or_else(|| "snapshot worker missing stream_fd".to_owned())?;
            snapshot_cmd::run_snapshot_worker(UnixStream::from(stream_fd), opts.test_pattern)
        }
        WorkerMode::Rt => {
            let mut it = fds.into_iter();
            let ctrl_fd = it
                .next()
                .ok_or_else(|| "rt worker missing ctrl_fd".to_owned())?;
            let data_fd = it
                .next()
                .ok_or_else(|| "rt worker missing data_fd".to_owned())?;
            rt_session::run_rt_audio_worker(
                UnixStream::from(ctrl_fd),
                UnixStream::from(data_fd),
                caller,
                opts.audio_test_tone,
            )
        }
        WorkerMode::Screen | WorkerMode::Virtual => {
            let mut it = fds.into_iter();
            let ctrl_fd = it
                .next()
                .ok_or_else(|| "worker missing ctrl_fd".to_owned())?;
            let data_fd = it
                .next()
                .ok_or_else(|| "worker missing data_fd".to_owned())?;
            let ctrl_stream = UnixStream::from(ctrl_fd);
            let data_stream = UnixStream::from(data_fd);
            if opts.test_pattern {
                run_test_pattern_worker(mode, caller, ctrl_stream, data_stream, &opts)
            } else {
                #[cfg(target_os = "linux")]
                {
                    crate::linux::run_linux_desk_worker(
                        ctrl_stream,
                        data_stream,
                        MultiMonitorWorkerConfig {
                            virtual_output: mode == WorkerMode::Virtual,
                            caller: caller.to_owned(),
                            data_sock_path: opts.data_sock,
                            codec_id: opts.codec.to_codec_id(),
                            target_fps: opts.fps,
                            bitrate_kbps: opts.bitrate_kbps,
                            min_bitrate_kbps: opts.min_bitrate_kbps,
                            max_bitrate_kbps: opts.max_bitrate_kbps,
                        },
                    )
                }
                #[cfg(not(target_os = "linux"))]
                {
                    let _ = (caller, ctrl_stream, data_stream);
                    Err(
                        "OS desktop capture for this platform lands in Phase 3; use --test-pattern to verify VideoToolbox end-to-end".to_owned(),
                    )
                }
            }
        }
    }
}

fn run_test_pattern_worker(
    mode: WorkerMode,
    caller: &str,
    ctrl_stream: UnixStream,
    data_stream: UnixStream,
    opts: &ServeOpts,
) -> Result<(), String> {
    let codec_id = opts.codec.to_codec_id();
    let encoder = create_media_encoder(codec_id)?;
    let mailbox = Arc::new(FrameMailbox::new());
    let producer = spawn_test_pattern_producer(Arc::clone(&mailbox), 1280, 720, opts.fps);
    let host = hostname_short();
    let title = format!("{host} test-pattern ({}, {caller})", mode.as_str());
    let res = run_desk_session(
        ctrl_stream,
        data_stream,
        DeskSessionConfig {
            title,
            codec_id,
            initial_width: 1280,
            initial_height: 720,
            target_fps: opts.fps,
            initial_bitrate_kbps: opts.bitrate_kbps,
            max_bitrate_kbps: opts.max_bitrate_kbps,
            min_bitrate_kbps: opts.min_bitrate_kbps,
            virtual_output: mode == WorkerMode::Virtual,
            max_virtual_dim: 4096,
            sibling_monitors: Vec::new(),
        },
        encoder,
        Arc::clone(&mailbox),
        Box::new(NullInputSink),
        None,
    );
    mailbox.close();
    let _ = producer.join();
    res
}

#[cfg(test)]
mod tests {
    use std::io::{BufRead as _, BufReader, Write as _};
    use std::os::unix::fs::PermissionsExt as _;
    use std::os::unix::net::UnixListener;
    use std::sync::mpsc;
    use std::time::{Duration, Instant};

    use super::*;

    fn private_temp_dir(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "g3d-desk-sup-{tag}-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map_or(0, |d| d.as_nanos())
        ));
        std::fs::create_dir_all(&dir).expect("mkdir");
        std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o700)).expect("chmod");
        dir
    }

    /// Proves zero-poll cold-boot `fs_watch`: `register_with_watch` blocks while `data.sock`
    /// does not exist yet, wakes immediately once `data.sock` binds, registers the capability,
    /// and exits cleanly on `StopSignal::trigger()` while blocked in `accept_or_stop`.
    #[test]
    fn cold_boot_fs_watch_registers_on_socket_appear_and_stops_cleanly() {
        let dir = private_temp_dir("cold-boot");
        let sock_path = dir.join("data.sock");
        let stop = StopSignal::new().expect("stop");
        let stop_bg = Arc::clone(&stop);
        let sock_bg = sock_path.clone();

        let (registered_tx, registered_rx) = mpsc::channel::<()>();
        let worker = thread::spawn(move || {
            let mut listener = register_with_watch(
                &sock_bg,
                "stage.desk.test/v1",
                &["latest_wins"],
                true,
                1,
                &stop_bg,
            )
            .expect("register_with_watch")
            .expect("listener registered");
            let _ = registered_tx.send(());
            // Block in accept_or_stop until StopSignal triggers.
            let accepted = listener
                .accept_or_stop(stop_bg.stop_fd())
                .expect("accept_or_stop");
            assert!(
                accepted.is_none(),
                "StopSignal must interrupt accept_or_stop"
            );
        });

        // Give watcher a moment to arm on the missing socket, then bind fake data.sock!
        thread::sleep(Duration::from_millis(40));
        let srv = UnixListener::bind(&sock_path).expect("bind fake data.sock");
        let (mut conn, _) = srv.accept().expect("accept listen req");
        let mut line = String::new();
        BufReader::new(conn.try_clone().expect("clone"))
            .read_line(&mut line)
            .expect("read listen req");
        assert!(
            line.contains("stage.desk.test/v1"),
            "unexpected req: {line}"
        );
        conn.write_all(b"{\"ok\":true,\"channel_id\":1}\n")
            .expect("write ack");

        registered_rx
            .recv_timeout(Duration::from_secs(2))
            .expect("fs_watch must wake immediately when data.sock appears");

        let t0 = Instant::now();
        stop.trigger();
        worker.join().expect("worker exit cleanly");
        assert!(
            t0.elapsed() < Duration::from_secs(1),
            "StopSignal must interrupt accept_or_stop immediately"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn stop_signal_interrupts_missing_socket_watch_immediately() {
        let dir = private_temp_dir("stop-watch");
        let sock_path = dir.join("missing.sock");
        let stop = StopSignal::new().expect("stop");
        let stop_bg = Arc::clone(&stop);
        let sock_bg = sock_path.clone();

        let worker = thread::spawn(move || {
            register_with_watch(
                &sock_bg,
                "stage.desk.test/v1",
                &["latest_wins"],
                true,
                1,
                &stop_bg,
            )
        });
        thread::sleep(Duration::from_millis(40));
        let t0 = Instant::now();
        stop.trigger();
        let res = worker.join().expect("join").expect("ok");
        assert!(res.is_none());
        assert!(t0.elapsed() < Duration::from_secs(1));
        let _ = std::fs::remove_dir_all(&dir);
    }
}
