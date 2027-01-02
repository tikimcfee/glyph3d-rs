//! Zero-idle supervisor (`g3d-desk serve`) and ephemeral worker process dispatch (`g3d-desk worker`).
//!
//! Event-driven lifecycle (zero polling timers):
//! - Cold-boot & `agent-busd` restart recovery wait on `<bus_dir>/data.sock` via
//!   [`local_sock::SocketWatcher`] (`inotify` on Linux, `kqueue` on macOS).
//! - Graceful `SIGTERM` / `SIGINT` installs an async-signal-safe [`SelfPipe`] handler that wakes
//!   every active `SocketWatcher` and `DataSockListener::accept_or_stop`, signals running child
//!   workers cleanly, reaps every child (zero zombies), and exits `0`.

use std::collections::HashMap;
use std::net::Shutdown;
use std::os::fd::{AsFd, AsRawFd, FromRawFd, OwnedFd, RawFd};
use std::os::unix::net::UnixStream;
use std::os::unix::process::CommandExt as _;
use std::path::{Path, PathBuf};
use std::process::{Child, Command};
use std::sync::atomic::{AtomicBool, AtomicI32, AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use glyph_media::{
    create_media_encoder, write_ctrl_msg, PairedControlMsg, CAP_DESK_RT, CAP_DESK_SCREEN,
    CAP_DESK_SNAPSHOT,
};
#[cfg(target_os = "linux")]
use glyph_media::{CAP_APP_CTL, CAP_DESK_VIRTUAL};
use local_sock::{recv_with_fds, send_with_fds, SelfPipe, SocketWatcher, WatchEvent, WatchWake};

#[cfg(target_os = "linux")]
use crate::app_ctl::{
    read_json_line, write_json_line, AppCtlReply, AppCtlRequest, AppRegistry, AppSessionInfo,
    AppWorkerInit, AppWorkerReady, APP_CTL_IO_TIMEOUT, APP_WORKER_READY_TIMEOUT,
};

/// Canonical `PairedControlMsg::Close` reason emitted by ephemeral workers on graceful `SIGTERM`
/// / `SIGINT` teardown (e.g. during `g3d-desk.service` restart).
pub(crate) const WORKER_SHUTDOWN_REASON: &str = "host g3d-desk restarting";

/// Send a graceful `PairedControlMsg::Close { reason }` on `ctrl_stream` and tear down both
/// sockets cleanly: `Shutdown::Write` sends FIN after `Close` so the peer reads the frame before
/// EOF, and `Shutdown::Read` unblocks any local reader on `ctrl_stream`.
pub(crate) fn send_shutdown_close(
    mut ctrl_stream: UnixStream,
    data_stream: UnixStream,
    reason: &str,
) {
    let _ = write_ctrl_msg(
        &mut ctrl_stream,
        &PairedControlMsg::close_with_reason(Some(reason.to_owned())),
    );
    let _ = ctrl_stream.shutdown(Shutdown::Write);
    let _ = ctrl_stream.shutdown(Shutdown::Read);
    let _ = data_stream.shutdown(Shutdown::Both);
}
use crate::data_sock::{AcceptError, DataSockListener, RegisterError};
#[cfg(not(target_os = "linux"))]
use crate::display::NoopDisplayBackend;
#[cfg(target_os = "linux")]
use crate::display::WorkerDisplayClient;
use crate::display::{serve_worker_display_ipc, DisplayController, VirtualSlotId};
use crate::idle_policy::IdleInhibitGrace;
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
    pub(crate) inhibit_grace: IdleInhibitGrace,
}

/// Process-wide write FD written by the async-signal-safe `SIGTERM`/`SIGINT` handler.
static SIG_PIPE_WRITE_FD: AtomicI32 = AtomicI32::new(-1);

#[cfg(target_os = "linux")]
#[inline]
fn errno_ptr() -> *mut libc::c_int {
    // SAFETY: `__errno_location` is async-signal-safe and returns this thread's errno slot.
    unsafe { libc::__errno_location() }
}

#[cfg(any(
    target_os = "macos",
    target_os = "ios",
    target_os = "freebsd",
    target_os = "openbsd",
    target_os = "netbsd",
    target_os = "dragonfly",
))]
#[inline]
fn errno_ptr() -> *mut libc::c_int {
    // SAFETY: `__error` is async-signal-safe and returns this thread's errno slot.
    unsafe { libc::__error() }
}

fn restore_default_termination_signals() {
    // SAFETY: restoring `SIG_DFL` for `SIGTERM`/`SIGINT`.
    unsafe {
        let mut sa: libc::sigaction = std::mem::zeroed();
        sa.sa_sigaction = libc::SIG_DFL;
        libc::sigemptyset(&raw mut sa.sa_mask);
        let _ = libc::sigaction(libc::SIGTERM, &raw const sa, std::ptr::null_mut());
        let _ = libc::sigaction(libc::SIGINT, &raw const sa, std::ptr::null_mut());
    }
    SIG_PIPE_WRITE_FD.store(-1, Ordering::Release);
}

extern "C" fn handle_termination_signal(_sig: libc::c_int) {
    let err_p = errno_ptr();
    // SAFETY: `err_p` points to this thread's valid `errno` storage.
    let saved_errno = unsafe { *err_p };
    let fd = SIG_PIPE_WRITE_FD.load(Ordering::Acquire);
    if fd >= 0 {
        let byte: u8 = 1;
        // SAFETY: `libc::write` is async-signal-safe (POSIX.1-2008); `fd` stays open for the
        // entire lifetime of `SignalGuard` (which owns `_sig_pipe`).
        let _ = unsafe { libc::write(fd, (&raw const byte).cast(), 1) };
    }
    // SAFETY: restore `errno` before returning from the signal handler.
    unsafe { *err_p = saved_errno };
}

type StopHook = Box<dyn FnOnce() + Send>;

/// Coordinated shutdown state shared by `g3d-desk serve` and ephemeral `g3d-desk worker`
/// processes: wakes `DataSockListener::accept_or_stop`, `DataSockListener::accept_timeout_or_stop`,
/// `DataSockListener::register_or_stop`, registered [`SocketWatcher`] handles, worker stop hooks,
/// and tracks active ephemeral worker PIDs so `SIGTERM`/`SIGINT` drains cleanly with zero zombies.
pub(crate) struct StopSignal {
    stopped: AtomicBool,
    pipe: SelfPipe,
    next_wake_id: AtomicU64,
    wakes: Mutex<HashMap<u64, WatchWake>>,
    hooks: Mutex<HashMap<u64, StopHook>>,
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
            hooks: Mutex::new(HashMap::new()),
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

    /// Trigger graceful shutdown: unblock all accept/watch waits, invoke registered worker stop
    /// hooks, and send `SIGTERM` to any currently running ephemeral worker child PIDs.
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
        let hooks: Vec<StopHook> = {
            let mut guard = self.hooks.lock().unwrap_or_else(|e| e.into_inner());
            guard.drain().map(|(_, f)| f).collect()
        };
        for hook in hooks {
            hook();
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

    /// Register a one-shot callback invoked immediately when this [`StopSignal`] triggers (or
    /// right away if already stopped). Dropping the returned [`StopHookGuard`] unregisters it.
    pub(crate) fn on_stop(self: &Arc<Self>, hook: impl FnOnce() + Send + 'static) -> StopHookGuard {
        let mut guard = self.hooks.lock().unwrap_or_else(|e| e.into_inner());
        if self.is_stopped() {
            drop(guard);
            hook();
            return StopHookGuard { registration: None };
        }
        let id = self.next_wake_id.fetch_add(1, Ordering::Relaxed);
        guard.insert(id, Box::new(hook));
        drop(guard);
        StopHookGuard {
            registration: Some((Arc::clone(self), id)),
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

/// RAII handle unregistering a stop hook registered via [`StopSignal::on_stop`].
pub(crate) struct StopHookGuard {
    registration: Option<(Arc<StopSignal>, u64)>,
}

impl Drop for StopHookGuard {
    fn drop(&mut self) {
        if let Some((stop, id)) = self.registration.take() {
            let mut guard = stop.hooks.lock().unwrap_or_else(|e| e.into_inner());
            guard.remove(&id);
        }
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
///
/// `_sig_pipe` is retained for the full lifetime of `SignalGuard` so even a signal racing with
/// `restore_default_termination_signals()` writes into an open pipe FD rather than a closed/reused FD.
struct SignalGuard {
    _sig_pipe: Arc<SelfPipe>,
    done_pipe: Arc<SelfPipe>,
    join: Option<thread::JoinHandle<()>>,
}

impl SignalGuard {
    fn install(
        stop: Arc<StopSignal>,
        role: &'static str,
        disarm_on_signal: bool,
    ) -> Result<Self, String> {
        let sig_pipe = Arc::new(SelfPipe::new().map_err(|e| format!("create signal pipe: {e}"))?);
        let done_pipe = Arc::new(SelfPipe::new().map_err(|e| format!("create done pipe: {e}"))?);
        SIG_PIPE_WRITE_FD.store(sig_pipe.write_fd(), Ordering::Release);

        // SAFETY: `handle_termination_signal` is strictly async-signal-safe (saves/restores
        // `errno`, loads `AtomicI32`, writes 1 byte to an `O_NONBLOCK` pipe held open by
        // `SignalGuard::_sig_pipe`) and `sa` is zero-initialized before configuring `SA_RESTART`.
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
                let mut triggered = false;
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
                        if disarm_on_signal {
                            // Disarm immediately so a second Ctrl-C/SIGTERM force-exits `serve`
                            // via SIG_DFL while `SignalGuard::_sig_pipe` keeps the pipe FD valid
                            // until drop. Workers stay armed until drop so back-to-back SIGINT +
                            // supervisor SIGTERM cannot abort graceful teardown.
                            restore_default_termination_signals();
                        }
                        if !triggered {
                            triggered = true;
                            log::info!(
                                "g3d-desk {role}: received termination signal; initiating graceful shutdown"
                            );
                            stop.trigger();
                        }
                        if disarm_on_signal {
                            break;
                        }
                    }
                }
            })
            .map_err(|e| format!("spawn signal waiter thread: {e}"))?;

        Ok(Self {
            _sig_pipe: sig_pipe,
            done_pipe,
            join: Some(join),
        })
    }
}

impl Drop for SignalGuard {
    fn drop(&mut self) {
        // Restore default handlers and clear `SIG_PIPE_WRITE_FD` BEFORE joining `sigwait` and
        // before `_sig_pipe` drops at the end of `Drop`.
        restore_default_termination_signals();
        self.done_pipe.signal();
        if let Some(j) = self.join.take() {
            let _ = j.join();
        }
    }
}

const RETRY_BACKOFF_MIN: Duration = Duration::from_millis(250);
const RETRY_BACKOFF_MAX: Duration = Duration::from_secs(2);

/// Sleep up to `delay` while remaining immediately interruptible by `stop_fd` (`poll(2)`).
/// Returns `true` if `stop_fd` fired before `delay` elapsed.
fn wait_stop_or_backoff(stop_fd: RawFd, delay: Duration) -> bool {
    let deadline = Instant::now() + delay;
    loop {
        let rem = deadline.saturating_duration_since(Instant::now());
        if rem.is_zero() {
            return false;
        }
        let timeout_ms = rem.as_millis().min(libc::c_int::MAX as u128) as libc::c_int;
        let mut pfd = libc::pollfd {
            fd: stop_fd,
            events: libc::POLLIN,
            revents: 0,
        };
        // SAFETY: `pfd` references `StopSignal`'s live pipe read FD.
        let rc = unsafe { libc::poll(&raw mut pfd, 1, timeout_ms.max(1)) };
        if rc < 0 {
            if std::io::Error::last_os_error().kind() == std::io::ErrorKind::Interrupted {
                continue;
            }
            return true;
        }
        if rc > 0 {
            return true;
        }
    }
}

/// Register `capability` on `sock_path` using an optional reused [`SocketWatcher`]:
/// - Missing/refused `data.sock` (`RegisterError::WaitSocket`) waits strictly via OS `fs_watch`
///   (`inotify` / `kqueue`, zero polling timers).
/// - Non-filesystem failures (`RegisterError::RetryBackoff`, e.g. duplicate listener while an
///   earlier instance drains, handshake timeout, or `EMFILE`) retry on a stop-interruptible
///   exponential backoff (`backoff_min..=backoff_max`) logging each distinct error at `warn`.
///
/// Returns `Ok(None)` immediately when `stop` triggers.
#[expect(
    clippy::too_many_arguments,
    reason = "internal helper threading reused SocketWatcher, backoff bounds, and deterministic test hook"
)]
fn register_with_watch_inner(
    sock_path: &Path,
    capability: &str,
    modes: &[&str],
    paired_control: bool,
    max_channels: usize,
    stop: &Arc<StopSignal>,
    mut watcher: Option<&mut SocketWatcher>,
    backoff_min: Duration,
    backoff_max: Duration,
    mut on_before_wait: impl FnMut(),
) -> Result<Option<DataSockListener>, String> {
    let mut last_err: Option<String> = None;
    let mut backoff = backoff_min;

    loop {
        if stop.is_stopped() {
            return Ok(None);
        }
        // Arm OS filesystem watch BEFORE connecting so a concurrent `agent-busd` bind is never missed.
        if let Some(ref mut w) = watcher {
            w.arm();
        }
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
            Err(RegisterError::WaitSocket(err)) => {
                if stop.is_stopped() {
                    return Ok(None);
                }
                backoff = backoff_min;
                if last_err.as_deref() != Some(err.as_str()) {
                    log::info!(
                        "g3d-desk: waiting via fs_watch for {} ({capability}: {err})",
                        sock_path.display()
                    );
                    last_err = Some(err);
                }
                on_before_wait();
                if let Some(ref mut w) = watcher {
                    match w.wait() {
                        WatchEvent::Changed => {}
                        WatchEvent::Woken | WatchEvent::Closed => {
                            if stop.is_stopped() {
                                return Ok(None);
                            }
                        }
                    }
                } else {
                    if wait_stop_or_backoff(stop.stop_fd(), backoff) || stop.is_stopped() {
                        return Ok(None);
                    }
                    backoff = backoff.saturating_mul(2).min(backoff_max);
                }
            }
            Err(RegisterError::RetryBackoff(err)) => {
                if stop.is_stopped() {
                    return Ok(None);
                }
                if last_err.as_deref() != Some(err.as_str()) {
                    log::warn!(
                        "g3d-desk: registration failed for {capability} on {} ({err}); retrying with backoff",
                        sock_path.display()
                    );
                    last_err = Some(err);
                }
                on_before_wait();
                if wait_stop_or_backoff(stop.stop_fd(), backoff) || stop.is_stopped() {
                    return Ok(None);
                }
                backoff = backoff.saturating_mul(2).min(backoff_max);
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
    let _sig_guard = SignalGuard::install(Arc::clone(&stop), "serve", true)?;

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
        #[cfg(target_os = "linux")]
        specs.push(CapabilitySpec {
            capability: CAP_APP_CTL.to_owned(),
            modes: &["reliable_stream"],
            paired_control: false,
            max_channels: 8,
            mode: WorkerMode::App,
        });
    }

    #[cfg(target_os = "linux")]
    let app_registry = Arc::new(AppRegistry::new());
    #[cfg(target_os = "linux")]
    let display_controller = Arc::new(DisplayController::new(Arc::new(
        crate::linux::kde_backend::KdeOutputBackend::new(),
    )));
    #[cfg(not(target_os = "linux"))]
    let display_controller = Arc::new(DisplayController::new(Arc::new(NoopDisplayBackend)));

    let handles: Vec<_> = specs
        .into_iter()
        .map(|spec| {
            #[cfg(target_os = "linux")]
            if spec.mode == WorkerMode::App {
                return spawn_app_ctl_accept_thread(
                    spec,
                    opts.clone(),
                    Arc::clone(&stop),
                    Arc::clone(&app_registry),
                );
            }
            spawn_accept_thread(
                spec,
                opts.clone(),
                Arc::clone(&stop),
                Arc::clone(&display_controller),
            )
        })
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
    display_controller: Arc<DisplayController>,
) -> thread::JoinHandle<()> {
    thread::Builder::new()
        .name(format!("g3d-desk-accept-{}", spec.mode.as_str()))
        .spawn(move || {
            let cap_name = spec.capability;
            // Allocate ONE OS SocketWatcher per capability accept thread for its entire lifetime
            // (falling back to supervised stop-interruptible backoff if inotify/kqueue setup fails).
            let (mut watcher, _wake_reg) =
                match SocketWatcher::new(opts.data_sock.clone(), None) {
                    Ok((w, wake)) => (Some(w), Some(stop.register_wake(wake))),
                    Err(err) => {
                        log::warn!(
                            "g3d-desk: fs_watch unavailable for {cap_name} ({err}); using supervised backoff"
                        );
                        (None, None)
                    }
                };
            while !stop.is_stopped() {
                let mut listener = match register_with_watch_inner(
                    &opts.data_sock,
                    &cap_name,
                    spec.modes,
                    spec.paired_control,
                    spec.max_channels,
                    &stop,
                    watcher.as_mut(),
                    RETRY_BACKOFF_MIN,
                    RETRY_BACKOFF_MAX,
                    || {},
                ) {
                    Ok(Some(l)) => {
                        log::info!("g3d-desk serve: listening on {cap_name} (0 MiB VRAM idle)");
                        l
                    }
                    Ok(None) => break,
                    Err(err) => {
                        log::warn!("g3d-desk: registration failed for {cap_name}: {err}");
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
                            let display_c = Arc::clone(&display_controller);
                            let mode = spec.mode;
                            let slot = stop.enter_reaper();
                            if thread::Builder::new()
                                .name(format!("g3d-desk-reap-{}", mode.as_str()))
                                .spawn(move || {
                                    let _slot = slot;
                                    if let Err(err) = spawn_ephemeral_worker(
                                        mode, &caller, fds, &opts_c, &stop_c, &display_c,
                                    ) {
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

/// RAII lease ensuring an allocated `(VirtualSlotId, epoch)` is ALWAYS released via epoch-guarded
/// [`DisplayController::finish_virtual_close_for_epoch`] after the worker process exits (or if
/// spawn/IPC fails before wait), without ever releasing a newer worker that reused `slot`.
/// Declared before [`ChildReaper`] so the child is killed and reaped first.
struct VirtualSlotLease {
    controller: Arc<DisplayController>,
    slot: VirtualSlotId,
    epoch: u64,
}

impl Drop for VirtualSlotLease {
    fn drop(&mut self) {
        self.controller
            .finish_virtual_close_for_epoch(self.slot, self.epoch);
    }
}

/// Spawn `g3d-desk worker` as a separate child process, hand over the accepted `data.sock` FDs
/// over an anonymous kernel `UnixStream::pair()` (zero `/tmp` paths, zero chmod race, zero
/// zombies — D12), serve display topology IPC for `screen`/`virtual` workers over that same
/// socketpair, and wait for exit so its GPU VRAM drops to `0 MiB`.
fn spawn_ephemeral_worker(
    mode: WorkerMode,
    caller: &str,
    fds: Vec<OwnedFd>,
    opts: &ServeOpts,
    stop: &Arc<StopSignal>,
    display_controller: &Arc<DisplayController>,
) -> Result<(), String> {
    let use_display_ipc =
        matches!(mode, WorkerMode::Screen | WorkerMode::Virtual) && !opts.test_pattern;
    let slot_lease = if use_display_ipc && mode == WorkerMode::Virtual {
        let (slot, epoch) = display_controller.allocate_virtual_slot();
        Some(VirtualSlotLease {
            controller: Arc::clone(display_controller),
            slot,
            epoch,
        })
    } else {
        None
    };
    let assigned_allocation = slot_lease.as_ref().map(|lease| (lease.slot, lease.epoch));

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
        .arg(opts.max_bitrate_kbps.to_string())
        .arg("--inhibit-hidden-grace-secs")
        .arg(opts.inhibit_grace.hidden.as_secs().to_string())
        .arg("--inhibit-idle-grace-secs")
        .arg(
            opts.inhibit_grace
                .visible_idle
                .map_or(0, |d| d.as_secs())
                .to_string(),
        );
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

    if use_display_ipc {
        if let Err(err) =
            serve_worker_display_ipc(parent_ipc, display_controller, assigned_allocation)
        {
            log::warn!(
                "g3d-desk: display IPC loop ({}, caller={caller}) failed: {err}",
                mode.as_str()
            );
        }
    } else {
        drop(parent_ipc);
    }

    let status = child
        .wait_clean()
        .map_err(|e| format!("wait worker: {e}"))?;
    // Idempotent crash-safety cleanup runs strictly AFTER the worker process has exited (so its
    // portal D-Bus connection has closed even after `SIGKILL`).
    drop(slot_lease);
    log::info!(
        "g3d-desk: worker ({}, caller={caller}) exited with {status} (VRAM reclaimed)",
        mode.as_str()
    );
    Ok(())
}

#[cfg(target_os = "linux")]
fn spawn_app_ctl_accept_thread(
    spec: CapabilitySpec,
    opts: ServeOpts,
    stop: Arc<StopSignal>,
    registry: Arc<AppRegistry>,
) -> thread::JoinHandle<()> {
    thread::Builder::new()
        .name("g3d-desk-accept-app-ctl".to_owned())
        .spawn(move || {
            let cap_name = spec.capability;
            let (mut watcher, _wake_reg) =
                match SocketWatcher::new(opts.data_sock.clone(), None) {
                    Ok((w, wake)) => (Some(w), Some(stop.register_wake(wake))),
                    Err(err) => {
                        log::warn!(
                            "g3d-desk: fs_watch unavailable for {cap_name} ({err}); using supervised backoff"
                        );
                        (None, None)
                    }
                };
            while !stop.is_stopped() {
                let mut listener = match register_with_watch_inner(
                    &opts.data_sock,
                    &cap_name,
                    spec.modes,
                    spec.paired_control,
                    spec.max_channels,
                    &stop,
                    watcher.as_mut(),
                    RETRY_BACKOFF_MIN,
                    RETRY_BACKOFF_MAX,
                    || {},
                ) {
                    Ok(Some(l)) => {
                        log::info!("g3d-desk serve: listening on {cap_name} (0 MiB VRAM idle)");
                        l
                    }
                    Ok(None) => break,
                    Err(err) => {
                        log::warn!("g3d-desk: registration failed for {cap_name}: {err}");
                        break;
                    }
                };

                loop {
                    if stop.is_stopped() {
                        break;
                    }
                    match listener.accept_or_stop(stop.stop_fd()) {
                        Ok(Some((notice, mut fds))) => {
                            let Some(fd) = fds.pop() else {
                                log::warn!("g3d-desk: {cap_name} delivery missing stream FD");
                                continue;
                            };
                            let stream = UnixStream::from(fd);
                            let caller = notice.caller;
                            let opts_c = opts.clone();
                            let stop_c = Arc::clone(&stop);
                            let reg_c = Arc::clone(&registry);
                            let slot = stop.enter_reaper();
                            if thread::Builder::new()
                                .name("g3d-desk-app-ctl".to_owned())
                                .spawn(move || {
                                    let _slot = slot;
                                    handle_app_ctl_stream(stream, &caller, &opts_c, &stop_c, &reg_c);
                                })
                                .is_err()
                            {
                                log::warn!("g3d-desk: failed spawning app-ctl handler thread");
                            }
                        }
                        Ok(None) => break,
                        Err(AcceptError::BadDelivery(err)) => {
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
        .expect("spawn app-ctl accept thread")
}

#[cfg(target_os = "linux")]
fn handle_app_ctl_stream(
    mut stream: UnixStream,
    caller: &str,
    opts: &ServeOpts,
    stop: &Arc<StopSignal>,
    registry: &Arc<AppRegistry>,
) {
    let _ = stream.set_read_timeout(Some(APP_CTL_IO_TIMEOUT));
    let _ = stream.set_write_timeout(Some(APP_CTL_IO_TIMEOUT));
    let req: AppCtlRequest = match read_json_line(&mut stream) {
        Ok(r) => r,
        Err(err) => {
            let _ = write_json_line(&mut stream, &AppCtlReply::Error { message: err });
            return;
        }
    };
    let reply = match req {
        AppCtlRequest::List => AppCtlReply::Sessions {
            sessions: registry.list_for_caller(caller),
        },
        AppCtlRequest::Stop { id } => match registry.stop_for_caller(&id, caller) {
            Ok(()) => AppCtlReply::Stopped { id },
            Err(message) => AppCtlReply::Error { message },
        },
        AppCtlRequest::Launch(mut spec) => match spec.validate_and_normalize() {
            Err(err) => AppCtlReply::Error { message: err },
            Ok(()) => match spawn_ephemeral_app_worker(spec, caller, opts, stop, registry) {
                Ok(info) => AppCtlReply::Launched(info),
                Err(err) => AppCtlReply::Error { message: err },
            },
        },
    };
    let _ = write_json_line(&mut stream, &reply);
}

#[cfg(target_os = "linux")]
fn spawn_ephemeral_app_worker(
    spec: crate::app_ctl::AppLaunchSpec,
    caller: &str,
    opts: &ServeOpts,
    stop: &Arc<StopSignal>,
    registry: &Arc<AppRegistry>,
) -> Result<AppSessionInfo, String> {
    registry.check_capacity()?;
    let exe = resolve_self_exe()?;
    let (mut parent_ipc, child_ipc) =
        UnixStream::pair().map_err(|e| format!("create app worker socketpair: {e}"))?;
    let _ = parent_ipc.set_read_timeout(Some(APP_WORKER_READY_TIMEOUT));
    let _ = parent_ipc.set_write_timeout(Some(APP_WORKER_READY_TIMEOUT));
    let child_raw_fd = child_ipc.as_raw_fd();

    let (id, video_cap, audio_cap) = registry.allocate_caps(spec.audio);
    let title = spec.display_title();
    let argv_copy = spec.argv.clone();

    let mut cmd = Command::new(&exe);
    cmd.arg("worker")
        .arg("--mode")
        .arg(WorkerMode::App.as_str())
        .arg("--ipc-fd")
        .arg(child_raw_fd.to_string())
        .arg("--data-sock")
        .arg(&opts.data_sock)
        .arg("--caller")
        .arg(caller)
        .arg("--codec")
        .arg(opts.codec.as_str())
        .arg("--fps")
        .arg(spec.fps.to_string())
        .arg("--bitrate-kbps")
        .arg(spec.bitrate_kbps.to_string())
        .arg("--min-bitrate-kbps")
        .arg(opts.min_bitrate_kbps.to_string())
        .arg("--max-bitrate-kbps")
        .arg(opts.max_bitrate_kbps.max(spec.bitrate_kbps).to_string());

    // SAFETY: clears `FD_CLOEXEC` exclusively on `child_raw_fd` prior to `exec`.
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
        .map_err(|e| format!("spawn app worker {}: {e}", exe.display()))?;
    let worker_pid = spawned.id();
    let child = ChildReaper::new(spawned, Arc::clone(stop));
    drop(child_ipc);

    let init = AppWorkerInit {
        id: id.clone(),
        video_cap: video_cap.clone(),
        audio_cap: audio_cap.clone(),
        spec,
    };
    write_json_line(&mut parent_ipc, &init)?;
    let ready: AppWorkerReady = read_json_line(&mut parent_ipc)?;
    drop(parent_ipc);
    if let AppWorkerReady::Error { message } = ready {
        return Err(message);
    }

    let info = AppSessionInfo {
        id: id.clone(),
        video_cap,
        audio_cap,
        title,
        argv: argv_copy,
        pid: worker_pid,
    };
    registry.insert(caller.to_owned(), info.clone());

    let reg_reap = Arc::clone(registry);
    let id_reap = id;
    let caller_owned = caller.to_owned();
    let slot = stop.enter_reaper();
    thread::Builder::new()
        .name("g3d-desk-reap-app".to_owned())
        .spawn(move || {
            let _slot = slot;
            // Observe worker exit WITHOUT reaping (`WNOWAIT`) first, remove from `AppRegistry`
            // under its lock BEFORE reaping the zombie so `Stop` can never signal a recycled PID.
            let raw = libc::id_t::from(worker_pid);
            loop {
                // SAFETY: `siginfo_t` is plain C POD valid when zeroed.
                let mut si: libc::siginfo_t = unsafe { std::mem::zeroed() };
                // SAFETY: `worker_pid` is our own unreaped child process.
                let rc = unsafe {
                    libc::waitid(libc::P_PID, raw, &raw mut si, libc::WEXITED | libc::WNOWAIT)
                };
                if rc == 0 {
                    break;
                }
                if std::io::Error::last_os_error().kind() != std::io::ErrorKind::Interrupted {
                    break;
                }
            }
            reg_reap.remove(&id_reap);
            let status = child.wait_clean();
            log::info!(
                "g3d-desk: app worker {id_reap} (caller={caller_owned}) exited: {status:?} (VRAM reclaimed)"
            );
        })
        .map_err(|e| format!("spawn app worker reaper: {e}"))?;

    Ok(info)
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
    // `WorkerMode::App` owns its own `AppSignalGuard` inside `wayland_app`; return BEFORE
    // installing the worker `SignalGuard` so signal dispositions never clobber each other.
    if mode == WorkerMode::App {
        #[cfg(target_os = "linux")]
        {
            // SAFETY: `ipc_fd` is the anonymous `UnixStream::pair()` inherited from `spawn_ephemeral_app_worker`.
            let ipc = unsafe { crate::linux::wayland_app::unix_stream_from_raw_fd(ipc_fd) };
            return crate::linux::wayland_app::run_linux_app_worker(
                ipc,
                &opts.data_sock,
                caller,
                opts.codec.to_codec_id(),
                opts.min_bitrate_kbps,
                opts.max_bitrate_kbps,
            );
        }
        #[cfg(not(target_os = "linux"))]
        {
            return Err(
                "remote single-app Wayland host worker is only supported on Linux".to_owned(),
            );
        }
    }
    let stop = StopSignal::new()?;
    let _sig_guard = SignalGuard::install(Arc::clone(&stop), "worker", false)?;
    // SAFETY: `ipc_fd` is the anonymous `UnixStream::pair()` descriptor explicitly inherited from
    // `spawn_ephemeral_worker` for this one-shot FD handoff and display IPC channel.
    let ipc = unsafe { UnixStream::from_raw_fd(ipc_fd) };
    // Restore `FD_CLOEXEC` immediately so any child process spawned by this worker can never
    // inherit `ipc_fd` and keep the supervisor's display IPC loop open past worker exit.
    {
        // SAFETY: `ipc` owns `ipc_fd` for the duration of these `fcntl(2)` calls.
        let flags = unsafe { libc::fcntl(ipc_fd, libc::F_GETFD) };
        if flags >= 0 {
            // SAFETY: sets `FD_CLOEXEC` exclusively on our owned `ipc_fd`.
            let _ = unsafe { libc::fcntl(ipc_fd, libc::F_SETFD, flags | libc::FD_CLOEXEC) };
        }
    }
    let mut magic = [0u8; 16];
    let (n, fds) =
        recv_with_fds(&ipc, &mut magic, 4).map_err(|e| format!("worker recv FDs: {e}"))?;
    if n == 0 || &magic[..n] != b"G3DW" {
        return Err("worker received invalid IPC handshake".to_owned());
    }

    match mode {
        WorkerMode::App => unreachable!("handled above"),
        WorkerMode::Snapshot => {
            drop(ipc);
            let mut it = fds.into_iter();
            let stream_fd = it
                .next()
                .ok_or_else(|| "snapshot worker missing stream_fd".to_owned())?;
            let stream = UnixStream::from(stream_fd);
            let _stop_hook = stream.try_clone().ok().map(|ctl| {
                stop.on_stop(move || {
                    let _ = ctl.shutdown(Shutdown::Both);
                })
            });
            if stop.is_stopped() {
                return Ok(());
            }
            let res = snapshot_cmd::run_snapshot_worker(stream, opts.test_pattern);
            if stop.is_stopped() {
                Ok(())
            } else {
                res
            }
        }
        WorkerMode::Rt => {
            drop(ipc);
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
                Some(Arc::clone(&stop)),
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
                drop(ipc);
                run_test_pattern_worker(mode, caller, ctrl_stream, data_stream, &opts, &stop)
            } else {
                #[cfg(target_os = "linux")]
                {
                    let display_client = match WorkerDisplayClient::connect_from_ipc(ipc) {
                        Ok(Some(client)) => Some(Arc::new(client)),
                        Ok(None) => None,
                        Err(err) => {
                            log::warn!(
                                "g3d-desk: display IPC handshake failed ({err}); continuing standalone"
                            );
                            None
                        }
                    };
                    let virtual_slot = display_client
                        .as_ref()
                        .and_then(|c| c.assigned_slot())
                        .map(|s| s.0);
                    crate::linux::run_linux_desk_worker(
                        ctrl_stream,
                        data_stream,
                        MultiMonitorWorkerConfig {
                            virtual_output: mode == WorkerMode::Virtual,
                            virtual_slot,
                            caller: caller.to_owned(),
                            data_sock_path: opts.data_sock,
                            codec_id: opts.codec.to_codec_id(),
                            target_fps: opts.fps,
                            bitrate_kbps: opts.bitrate_kbps,
                            min_bitrate_kbps: opts.min_bitrate_kbps,
                            max_bitrate_kbps: opts.max_bitrate_kbps,
                            inhibit_grace: opts.inhibit_grace,
                        },
                        Some(Arc::clone(&stop)),
                        display_client,
                    )
                }
                #[cfg(not(target_os = "linux"))]
                {
                    drop(ipc);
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
    worker_stop: &Arc<StopSignal>,
) -> Result<(), String> {
    if worker_stop.is_stopped() {
        send_shutdown_close(ctrl_stream, data_stream, WORKER_SHUTDOWN_REASON);
        return Ok(());
    }
    let codec_id = opts.codec.to_codec_id();
    let encoder = create_media_encoder(codec_id)?;
    let mailbox = Arc::new(FrameMailbox::new());
    let _stop_hook = {
        let mb = Arc::clone(&mailbox);
        worker_stop.on_stop(move || {
            mb.close_with_shutdown_reason(WORKER_SHUTDOWN_REASON.to_owned());
        })
    };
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
            max_virtual_dim: if codec_id == glyph_media::CodecId::HevcAnnexB {
                7680
            } else {
                4096
            },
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

    static TEST_SEQ: AtomicU64 = AtomicU64::new(0);

    /// Short `/tmp/g3d-d-...` scratch directory guaranteed well under macOS `SUN_LEN` (104 bytes).
    fn private_temp_dir(tag: &str) -> PathBuf {
        let dir = PathBuf::from(format!(
            "/tmp/g3d-d-{tag}-{}-{}",
            std::process::id(),
            TEST_SEQ.fetch_add(1, Ordering::Relaxed)
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("mkdir");
        std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o700)).expect("chmod");
        dir
    }

    /// Wait up to `timeout` for a client connection on `srv` via `poll(2)` (zero sleeps) so a
    /// lost watcher wakeup fails cleanly in 2 s instead of blocking `srv.accept()` forever.
    fn accept_with_timeout(
        srv: &UnixListener,
        timeout: Duration,
    ) -> std::os::unix::net::UnixStream {
        use std::os::fd::AsRawFd as _;
        let mut pfd = libc::pollfd {
            fd: srv.as_raw_fd(),
            events: libc::POLLIN,
            revents: 0,
        };
        let timeout_ms = i32::try_from(timeout.as_millis()).unwrap_or(i32::MAX);
        // SAFETY: `pfd` points to one valid `pollfd` entry for the live `UnixListener` fd.
        let rc = unsafe { libc::poll(&raw mut pfd, 1, timeout_ms) };
        assert!(
            rc > 0,
            "timed out after {timeout:?} waiting for watcher to connect to fake data.sock (rc={rc})"
        );
        srv.accept().expect("accept listen req").0
    }

    /// Publish a fake `data.sock` atomically after `listen(2)` (bind a temp sibling, chmod `0600`,
    /// then `rename(2)` into place), matching production `DataSockServer::bind`. Plain
    /// `UnixListener::bind(&sock_path)` emits `IN_CREATE` between `bind(2)` and `listen(2)`, so a
    /// racing watcher that connects before `listen(2)` gets `ECONNREFUSED` and has no later
    /// filesystem event to wake on.
    fn publish_fake_data_sock(sock_path: &Path) -> UnixListener {
        let mut tmp_name = sock_path.file_name().expect("sock filename").to_os_string();
        tmp_name.push("~");
        let tmp_path = sock_path.with_file_name(tmp_name);
        let _ = std::fs::remove_file(&tmp_path);
        let srv = UnixListener::bind(&tmp_path).expect("bind temp fake data.sock");
        std::fs::set_permissions(&tmp_path, std::fs::Permissions::from_mode(0o600))
            .expect("chmod temp fake data.sock");
        std::fs::rename(&tmp_path, sock_path).expect("atomically publish fake data.sock");
        srv
    }

    /// Proves zero-poll cold-boot `fs_watch`: `register_with_watch_inner` fails its first connect
    /// on missing `d.sock`, enters `SocketWatcher::wait()`, wakes immediately once `d.sock` binds,
    /// registers the capability, and exits cleanly on `StopSignal::trigger()` while blocked in
    /// `accept_or_stop`.
    #[test]
    fn cold_boot_fs_watch_registers_on_socket_appear_and_stops_cleanly() {
        let dir = private_temp_dir("cb");
        let sock_path = dir.join("d.sock");
        let stop = StopSignal::new().expect("stop");
        let stop_bg = Arc::clone(&stop);
        let sock_bg = sock_path.clone();

        let (entered_wait_tx, entered_wait_rx) = mpsc::channel::<()>();
        let (registered_tx, registered_rx) = mpsc::channel::<()>();
        let worker = thread::spawn(move || {
            let (mut watcher, wake) = SocketWatcher::new(sock_bg.clone(), None).expect("watcher");
            let _reg = stop_bg.register_wake(wake);
            let mut listener = register_with_watch_inner(
                &sock_bg,
                "stage.desk.test/v1",
                &["latest_wins"],
                true,
                1,
                &stop_bg,
                Some(&mut watcher),
                RETRY_BACKOFF_MIN,
                RETRY_BACKOFF_MAX,
                || {
                    let _ = entered_wait_tx.send(());
                },
            )
            .expect("register_with_watch_inner")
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

        // Deterministically wait until `watcher.arm()` + first missing-socket attempt completed
        // before publishing fake `d.sock` (zero wall-clock sleeps!).
        entered_wait_rx
            .recv_timeout(Duration::from_secs(2))
            .expect("register loop must arm fs_watch on missing socket");
        let srv = publish_fake_data_sock(&sock_path);
        let mut conn = accept_with_timeout(&srv, Duration::from_secs(2));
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

    /// Proves `register_with_watch_inner` recovers from a dead stale `d.sock` (`ECONNREFUSED`)
    /// once a fresh server atomically replaces the socket via bind-temp + rename.
    #[test]
    fn cold_boot_fs_watch_registers_when_stale_socket_is_atomically_replaced() {
        let dir = private_temp_dir("stale");
        let sock_path = dir.join("d.sock");
        {
            // Leave a dead socket inode on disk so initial connect returns ECONNREFUSED.
            let _dead = UnixListener::bind(&sock_path).expect("bind stale socket");
        }
        assert!(sock_path.exists(), "stale socket path must remain on disk");

        let stop = StopSignal::new().expect("stop");
        let stop_bg = Arc::clone(&stop);
        let sock_bg = sock_path.clone();
        let (entered_wait_tx, entered_wait_rx) = mpsc::channel::<()>();
        let (registered_tx, registered_rx) = mpsc::channel::<()>();
        let worker = thread::spawn(move || {
            let (mut watcher, wake) = SocketWatcher::new(sock_bg.clone(), None).expect("watcher");
            let _reg = stop_bg.register_wake(wake);
            let mut listener = register_with_watch_inner(
                &sock_bg,
                "stage.desk.test/v1",
                &["latest_wins"],
                true,
                1,
                &stop_bg,
                Some(&mut watcher),
                RETRY_BACKOFF_MIN,
                RETRY_BACKOFF_MAX,
                || {
                    let _ = entered_wait_tx.send(());
                },
            )
            .expect("register_with_watch_inner")
            .expect("listener registered");
            let _ = registered_tx.send(());
            let accepted = listener
                .accept_or_stop(stop_bg.stop_fd())
                .expect("accept_or_stop");
            assert!(
                accepted.is_none(),
                "StopSignal must interrupt accept_or_stop"
            );
        });

        entered_wait_rx
            .recv_timeout(Duration::from_secs(2))
            .expect("register loop must wait on stale ECONNREFUSED socket");
        let srv = publish_fake_data_sock(&sock_path);
        let mut conn = accept_with_timeout(&srv, Duration::from_secs(2));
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
            .expect("fs_watch must wake on atomic socket replacement");
        stop.trigger();
        worker.join().expect("worker exit cleanly");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Proves `register_with_watch_inner` wakes without polling when `d.sock`'s parent directory
    /// does not exist at startup and is later created before `d.sock` is published.
    #[test]
    fn cold_boot_fs_watch_registers_when_missing_parent_dir_appears() {
        let root = private_temp_dir("nodir");
        let bus_dir = root.join("bus");
        let sock_path = bus_dir.join("d.sock");

        let stop = StopSignal::new().expect("stop");
        let stop_bg = Arc::clone(&stop);
        let sock_bg = sock_path.clone();
        let (entered_wait_tx, entered_wait_rx) = mpsc::channel::<()>();
        let (registered_tx, registered_rx) = mpsc::channel::<()>();
        let worker = thread::spawn(move || {
            let (mut watcher, wake) = SocketWatcher::new(sock_bg.clone(), None).expect("watcher");
            let _reg = stop_bg.register_wake(wake);
            let mut listener = register_with_watch_inner(
                &sock_bg,
                "stage.desk.test/v1",
                &["latest_wins"],
                true,
                1,
                &stop_bg,
                Some(&mut watcher),
                RETRY_BACKOFF_MIN,
                RETRY_BACKOFF_MAX,
                || {
                    let _ = entered_wait_tx.send(());
                },
            )
            .expect("register_with_watch_inner")
            .expect("listener registered");
            let _ = registered_tx.send(());
            let accepted = listener
                .accept_or_stop(stop_bg.stop_fd())
                .expect("accept_or_stop");
            assert!(
                accepted.is_none(),
                "StopSignal must interrupt accept_or_stop"
            );
        });

        entered_wait_rx
            .recv_timeout(Duration::from_secs(2))
            .expect("register loop must arm ancestor watch when parent dir is missing");
        std::fs::create_dir(&bus_dir).expect("mkdir bus");
        std::fs::set_permissions(&bus_dir, std::fs::Permissions::from_mode(0o700))
            .expect("chmod bus");
        let srv = publish_fake_data_sock(&sock_path);
        let mut conn = accept_with_timeout(&srv, Duration::from_secs(2));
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
            .expect("fs_watch must wake once missing parent dir and socket appear");
        stop.trigger();
        worker.join().expect("worker exit cleanly");
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn stop_signal_interrupts_missing_socket_watch_immediately() {
        let dir = private_temp_dir("sw");
        let sock_path = dir.join("m.sock");
        let stop = StopSignal::new().expect("stop");
        let stop_bg = Arc::clone(&stop);
        let sock_bg = sock_path.clone();

        let (entered_wait_tx, entered_wait_rx) = mpsc::channel::<()>();
        let worker = thread::spawn(move || {
            let (mut watcher, wake) = SocketWatcher::new(sock_bg.clone(), None).expect("watcher");
            let _reg = stop_bg.register_wake(wake);
            register_with_watch_inner(
                &sock_bg,
                "stage.desk.test/v1",
                &["latest_wins"],
                true,
                1,
                &stop_bg,
                Some(&mut watcher),
                RETRY_BACKOFF_MIN,
                RETRY_BACKOFF_MAX,
                || {
                    let _ = entered_wait_tx.send(());
                },
            )
        });
        entered_wait_rx
            .recv_timeout(Duration::from_secs(2))
            .expect("worker must enter fs_watch wait");
        let t0 = Instant::now();
        stop.trigger();
        let res = worker.join().expect("join").expect("ok");
        assert!(res.is_none());
        assert!(t0.elapsed() < Duration::from_secs(1));
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Proves I2 fix: a transient busd `Rejected` reply (e.g. duplicate listener while an older
    /// instance exits) produces ZERO filesystem events on `d.sock`, yet `register_with_watch_inner`
    /// retries on supervised backoff and registers cleanly; and `StopSignal::trigger()` interrupts
    /// an active backoff wait immediately.
    #[test]
    fn transient_rejected_retries_without_fs_events_and_stops_cleanly() {
        let dir = private_temp_dir("rej");
        let sock_path = dir.join("d.sock");
        let srv = UnixListener::bind(&sock_path).expect("bind fake data.sock");

        let server = thread::spawn(move || {
            // Attempt 1: busd rejects with duplicate-listener error (no FS event on d.sock!).
            let (mut c1, _) = srv.accept().expect("accept 1");
            let mut l1 = String::new();
            BufReader::new(c1.try_clone().expect("clone 1"))
                .read_line(&mut l1)
                .expect("read 1");
            c1.write_all(
                b"{\"ok\":false,\"code\":\"refused\",\"error\":\"capability already active\"}\n",
            )
            .expect("reject 1");
            drop(c1);

            // Attempt 2: backoff retry succeeds!
            let (mut c2, _) = srv.accept().expect("accept 2");
            let mut l2 = String::new();
            BufReader::new(c2.try_clone().expect("clone 2"))
                .read_line(&mut l2)
                .expect("read 2");
            c2.write_all(b"{\"ok\":true,\"channel_id\":2}\n")
                .expect("ack 2");
            c2
        });

        let stop = StopSignal::new().expect("stop");
        let stop_bg = Arc::clone(&stop);
        let sock_bg = sock_path.clone();
        let (done_tx, done_rx) = mpsc::channel();
        let reg_thread = thread::spawn(move || {
            let (mut watcher, wake) = SocketWatcher::new(sock_bg.clone(), None).expect("watcher");
            let _reg = stop_bg.register_wake(wake);
            let res = register_with_watch_inner(
                &sock_bg,
                "stage.desk.test/v1",
                &["latest_wins"],
                true,
                1,
                &stop_bg,
                Some(&mut watcher),
                Duration::from_millis(20),
                Duration::from_millis(100),
                || {},
            );
            let _ = done_tx.send(res);
        });
        let listener = match done_rx.recv_timeout(Duration::from_secs(2)) {
            Ok(Ok(Some(l))) => l,
            Ok(Ok(None)) => {
                let _ = reg_thread.join();
                panic!("registration unexpectedly stopped before succeeding");
            }
            Ok(Err(err)) => {
                let _ = reg_thread.join();
                panic!("registration returned error: {err}");
            }
            Err(err) => {
                stop.trigger();
                let _ = reg_thread.join();
                panic!("must succeed after transient rejection without FS events ({err})");
            }
        };
        drop(listener);
        reg_thread.join().expect("reg thread 1");
        let _c2 = server.join().expect("server 1");

        // Second phase: persistent rejection must still unwind immediately on StopSignal::trigger()
        // even during a long 2-second backoff window.
        let sock2 = dir.join("d2.sock");
        let srv2 = UnixListener::bind(&sock2).expect("bind fake data.sock 2");
        let server2 = thread::spawn(move || {
            let (mut c1, _) = srv2.accept().expect("accept persist");
            let mut l1 = String::new();
            BufReader::new(c1.try_clone().expect("clone"))
                .read_line(&mut l1)
                .expect("read");
            c1.write_all(b"{\"ok\":false,\"code\":\"refused\",\"error\":\"still active\"}\n")
                .expect("reject");
        });
        let stop2 = StopSignal::new().expect("stop2");
        let stop2_bg = Arc::clone(&stop2);
        let sock2_bg = sock2.clone();
        let (entered_backoff_tx, entered_backoff_rx) = mpsc::channel::<()>();
        let w2 = thread::spawn(move || {
            let (mut watcher, wake) = SocketWatcher::new(sock2_bg.clone(), None).expect("w2");
            let _reg = stop2_bg.register_wake(wake);
            register_with_watch_inner(
                &sock2_bg,
                "stage.desk.test/v1",
                &["latest_wins"],
                true,
                1,
                &stop2_bg,
                Some(&mut watcher),
                Duration::from_secs(2),
                Duration::from_secs(2),
                || {
                    let _ = entered_backoff_tx.send(());
                },
            )
        });
        entered_backoff_rx
            .recv_timeout(Duration::from_secs(2))
            .expect("must enter retry backoff");
        let t0 = Instant::now();
        stop2.trigger();
        let res2 = w2.join().expect("join w2").expect("ok");
        assert!(res2.is_none());
        assert!(
            t0.elapsed() < Duration::from_secs(1),
            "StopSignal must interrupt backoff wait immediately (elapsed={:?})",
            t0.elapsed()
        );
        server2.join().expect("server 2");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn app_ctl_stream_scopes_list_and_stop_to_caller() {
        let stop = StopSignal::new().expect("stop");
        let registry = Arc::new(AppRegistry::new());
        let opts = ServeOpts {
            data_sock: PathBuf::from("/tmp/nonexistent-data.sock"),
            codec: CodecArg::Hevc,
            fps: 60,
            bitrate_kbps: 20_000,
            min_bitrate_kbps: 2_000,
            max_bitrate_kbps: 50_000,
            test_pattern: false,
            audio_test_tone: false,
            inhibit_grace: IdleInhibitGrace::default(),
        };
        registry.insert(
            "peer-a".to_owned(),
            AppSessionInfo {
                id: "s1".to_owned(),
                video_cap: "stage.app.s1/v1".to_owned(),
                audio_cap: Some("stage.app.s1.rt/v1".to_owned()),
                title: "Spire".to_owned(),
                argv: vec!["./SlayTheSpire".to_owned()],
                pid: u32::MAX,
            },
        );

        let rpc = |caller: &str, req: &AppCtlRequest| -> AppCtlReply {
            let (mut client, server) = UnixStream::pair().expect("pair");
            write_json_line(&mut client, req).expect("write req");
            handle_app_ctl_stream(server, caller, &opts, &stop, &registry);
            read_json_line(&mut client).expect("read reply")
        };

        // Owner sees its session; another peer sees an empty list.
        match rpc("peer-a", &AppCtlRequest::List) {
            AppCtlReply::Sessions { sessions } => {
                assert_eq!(sessions.len(), 1);
                assert_eq!(sessions[0].id, "s1");
            }
            other => panic!("expected Sessions for peer-a, got {other:?}"),
        }
        match rpc("peer-b", &AppCtlRequest::List) {
            AppCtlReply::Sessions { sessions } => assert!(sessions.is_empty()),
            other => panic!("expected empty Sessions for peer-b, got {other:?}"),
        }

        // Another peer cannot stop peer-a's session and must not remove it.
        match rpc(
            "peer-b",
            &AppCtlRequest::Stop {
                id: "s1".to_owned(),
            },
        ) {
            AppCtlReply::Error { message } => {
                assert!(
                    message.contains("another peer"),
                    "expected caller-ownership denial, got {message:?}"
                );
            }
            other => panic!("expected Error for cross-caller Stop, got {other:?}"),
        }
        assert_eq!(registry.list_for_caller("peer-a").len(), 1);

        // Malformed JSON returns a structured Error reply instead of dropping silently.
        let (mut bad_client, bad_server) = UnixStream::pair().expect("bad pair");
        bad_client.write_all(b"{not-json}\n").expect("write bad");
        handle_app_ctl_stream(bad_server, "peer-a", &opts, &stop, &registry);
        match read_json_line::<AppCtlReply, _>(&mut bad_client).expect("read err") {
            AppCtlReply::Error { .. } => {}
            other => panic!("expected Error for malformed request, got {other:?}"),
        }
    }

    #[test]
    fn virtual_slot_lease_drop_is_epoch_guarded_against_reused_slots() {
        let ctl = Arc::new(DisplayController::new(Arc::new(
            crate::display::types::NoopDisplayBackend,
        )));

        // Worker A allocates slot 1 (epoch 1), registers, and closes cleanly via IPC while its
        // supervisor `VirtualSlotLease` is still alive waiting on process exit.
        let (slot_a, epoch_a) = ctl.allocate_virtual_slot();
        let lease_a = VirtualSlotLease {
            controller: Arc::clone(&ctl),
            slot: slot_a,
            epoch: epoch_a,
        };
        ctl.register_virtual(slot_a, epoch_a, Some("Virtual-A"), 1920, 1080, 100)
            .expect("register A");
        ctl.finish_virtual_close_for_epoch(slot_a, epoch_a);

        // Worker B reconnects immediately and reuses slot 1 under epoch 2.
        let (slot_b, epoch_b) = ctl.allocate_virtual_slot();
        assert_eq!(slot_b, slot_a);
        assert!(epoch_b > epoch_a);
        let lease_b = VirtualSlotLease {
            controller: Arc::clone(&ctl),
            slot: slot_b,
            epoch: epoch_b,
        };
        ctl.register_virtual(slot_b, epoch_b, Some("Virtual-B"), 1920, 1080, 100)
            .expect("register B");

        // Dropping Worker A's stale lease MUST NOT release Worker B's slot!
        drop(lease_a);
        assert_eq!(ctl.excluded_virtual_mapping_ids(), vec!["Virtual-B"]);

        // Dropping Worker B's lease cleans up Worker B's slot on crash/exit.
        drop(lease_b);
        assert!(ctl.excluded_virtual_mapping_ids().is_empty());
    }
}
