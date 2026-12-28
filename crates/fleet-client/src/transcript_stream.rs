//! Zero-poll live transcript follower dialing `rmuxai`'s `<bus_dir>/stream.sock`
//! (`transcript/<agent>` or `transcript-session/<id>`) with automatic reconnect resume and
//! backward history paging via `control.sock` (`OP_TRANSCRIPT`).
//!
//! Liveness is strictly event-driven (zero timers, zero polling loops, zero sleeps):
//! - Connected: the stream thread blocks in bounded line reads on `stream.sock`.
//! - Disconnected (bus down / socket absent): parks in kernel `SocketWatcher` (`inotify`/`kqueue`).
//! - Remote host offline (`host_offline`/`not_ready`/`bus_down`): parks on `stream.sock`
//!   `watch_links` until the target host or bus comes back up.
//! - Backward history paging (`request_older_page`): wakes a dedicated condvar-parked pager thread
//!   to issue one `OP_TRANSCRIPT { tail: true, until: first_at }` RPC over `control.sock` without
//!   blocking live stream reads.
//! - Teardown (`stop` / `Drop`): sets `stopped`, shuts down active sockets, triggers/drops
//!   `WatchWake`, wakes the pager condvar, and joins worker threads cleanly.

use std::io::{BufRead, BufReader, Read as _, Write as _};
use std::net::Shutdown;
use std::os::fd::AsRawFd as _;
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex, MutexGuard};
use std::thread::{self, JoinHandle};

use agent_wire::{
    parse_control_line_bytes, ControlHelloData, ControlLine, ControlOp, ControlRequest,
    TranscriptRequest, TranscriptResponse, TranscriptStreamFrame, TranscriptStreamStart,
    OP_TRANSCRIPT, TRANSCRIPT_OFFSET_NONE, TRANSCRIPT_SESSION_SERVICE_PREFIX,
};
use local_sock::fs_watch::{SocketWatcher, WatchEvent, WatchWake};
use local_sock::{
    check_socket_parent, configure_nosigpipe_fd, current_uid, local_machine_hostname,
    verify_peer_uid,
};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

use crate::control::WRITE_TIMEOUT;
use crate::fleet::{Wake, DEFAULT_TRANSCRIPT_MAX_BYTES};
use crate::transcript_fold::{token_generation, TranscriptFold};

/// Cap on one NDJSON line read from `stream.sock` (4 MiB; well above `rmuxai`'s 2 MiB remote cap).
const MAX_STREAM_LINE: u64 = 4 * 1024 * 1024 + 1;

/// Cap on one NDJSON reply line read from `control.sock` (matches `control.rs`'s 16 MiB cap).
const MAX_CONTROL_LINE: u64 = 16 * 1024 * 1024 + 1;

/// Cap on a single `watch_links` NDJSON line (4 KiB).
const MAX_WATCH_LINE: u64 = 4096 + 1;

/// Which live transcript stream to follow over `stream.sock`.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub enum TranscriptTarget {
    /// Follow a store-registered fleet agent (`transcript/<name>` on `host`, or local when `None`).
    Agent { name: String, host: Option<String> },
    /// Follow an exact session ID (`transcript-session/<session_id>` on `host`).
    Session {
        session_id: String,
        host: Option<String>,
    },
}

impl TranscriptTarget {
    fn host(&self) -> Option<&str> {
        match self {
            Self::Agent { host, .. } | Self::Session { host, .. } => {
                host.as_deref().map(str::trim).filter(|h| !h.is_empty())
            }
        }
    }

    fn service(&self) -> Result<String, &'static str> {
        match self {
            Self::Agent { name, .. } => {
                let name = name.trim();
                if name.is_empty() {
                    return Err("empty transcript agent name");
                }
                Ok(format!("transcript/{name}"))
            }
            Self::Session { session_id, .. } => {
                let sid = session_id.trim();
                if sid.is_empty() {
                    return Err("empty transcript session_id");
                }
                Ok(format!("{TRANSCRIPT_SESSION_SERVICE_PREFIX}{sid}"))
            }
        }
    }
}

/// Live connection state of a [`TranscriptFollower`].
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub enum TranscriptFollowState {
    #[default]
    Connecting,
    Live,
    Reconnecting,
    Ended,
    Error(String),
}

/// Shared state snapshot exposed by [`TranscriptFollower`].
#[derive(Clone, Debug)]
struct SharedFollowerState {
    state: TranscriptFollowState,
    loading_older: bool,
    fold: TranscriptFold,
}

#[derive(Clone, Debug)]
struct OlderPageReq {
    until: i64,
    session_token: String,
}

struct Shared {
    stream_sock: PathBuf,
    control_sock: Option<PathBuf>,
    target: TranscriptTarget,
    wake: Wake,
    data: Mutex<SharedFollowerState>,
    stopped: AtomicBool,
    active_stream: Mutex<Option<UnixStream>>,
    active_control: Mutex<Option<UnixStream>>,
    watcher_wake: Mutex<Option<WatchWake>>,
    pager_req: Mutex<Option<OlderPageReq>>,
    pager_cv: Condvar,
}

impl Shared {
    fn data(&self) -> MutexGuard<'_, SharedFollowerState> {
        self.data.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn set_state(&self, next: TranscriptFollowState) -> bool {
        let mut g = self.data();
        if g.state == next {
            return false;
        }
        g.state = next;
        true
    }

    fn set_error(&self, msg: String) {
        {
            let mut g = self.data();
            g.fold.last_error = Some(msg.clone());
            g.fold.generation = g.fold.generation.wrapping_add(1);
            g.state = TranscriptFollowState::Error(msg);
        }
        (self.wake)();
    }

    fn register_active_stream(&self, sock: &UnixStream) -> bool {
        let mut guard = self.active_stream.lock().unwrap_or_else(|e| e.into_inner());
        if self.stopped.load(Ordering::SeqCst) {
            let _ = sock.shutdown(Shutdown::Both);
            return false;
        }
        let Ok(cloned) = sock.try_clone() else {
            let _ = sock.shutdown(Shutdown::Both);
            return false;
        };
        *guard = Some(cloned);
        true
    }

    fn clear_active_stream(&self) {
        self.active_stream
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .take();
    }

    fn register_active_control(&self, sock: &UnixStream) -> bool {
        let mut guard = self
            .active_control
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        if self.stopped.load(Ordering::SeqCst) {
            let _ = sock.shutdown(Shutdown::Both);
            return false;
        }
        let Ok(cloned) = sock.try_clone() else {
            let _ = sock.shutdown(Shutdown::Both);
            return false;
        };
        *guard = Some(cloned);
        true
    }

    fn clear_active_control(&self) {
        self.active_control
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .take();
    }
}

/// Handle to a background event-driven transcript stream worker (stops cleanly on drop).
pub struct TranscriptFollower {
    shared: Arc<Shared>,
    stream_thread: Mutex<Option<JoinHandle<()>>>,
    pager_thread: Mutex<Option<JoinHandle<()>>>,
}

impl TranscriptFollower {
    /// Spawn a zero-poll background follower on `stream_sock` for `target`, waking the caller via
    /// `wake` whenever frames arrive, history pages prepend, or connection state changes.
    #[must_use]
    pub fn start(
        stream_sock: PathBuf,
        control_sock: Option<PathBuf>,
        target: TranscriptTarget,
        wake: Wake,
    ) -> Self {
        let shared = Arc::new(Shared {
            stream_sock: stream_sock.clone(),
            control_sock,
            target,
            wake,
            data: Mutex::new(SharedFollowerState {
                state: TranscriptFollowState::Connecting,
                loading_older: false,
                fold: TranscriptFold::new(),
            }),
            stopped: AtomicBool::new(false),
            active_stream: Mutex::new(None),
            active_control: Mutex::new(None),
            watcher_wake: Mutex::new(None),
            pager_req: Mutex::new(None),
            pager_cv: Condvar::new(),
        });

        let stream_thread = match SocketWatcher::new(stream_sock, None) {
            Ok((watcher, watch_wake)) => {
                *shared
                    .watcher_wake
                    .lock()
                    .unwrap_or_else(|e| e.into_inner()) = Some(watch_wake);
                let s = Arc::clone(&shared);
                match thread::Builder::new()
                    .name("fleet-tx-stream".into())
                    .spawn(move || run_stream_worker(&s, watcher))
                {
                    Ok(h) => Some(h),
                    Err(e) => {
                        shared.set_error(format!("spawning transcript stream worker: {e}"));
                        None
                    }
                }
            }
            Err(e) => {
                shared.set_error(format!("creating stream.sock watcher: {e}"));
                None
            }
        };

        Self {
            shared,
            stream_thread: Mutex::new(stream_thread),
            pager_thread: Mutex::new(None),
        }
    }

    /// Monotonic fold generation counter for cheap change detection before cloning/rebuilding UI.
    #[must_use]
    pub fn generation(&self) -> u64 {
        self.shared.data().fold.generation
    }

    /// Current connection state and whether a backward history page fetch is in flight.
    #[must_use]
    pub fn status(&self) -> (TranscriptFollowState, bool) {
        let g = self.shared.data();
        (g.state.clone(), g.loading_older)
    }

    /// Inspect the current [`TranscriptFold`] under lock without cloning the entire transcript.
    pub fn with_fold<R>(
        &self,
        f: impl FnOnce(&TranscriptFollowState, bool, &TranscriptFold) -> R,
    ) -> R {
        let g = self.shared.data();
        f(&g.state, g.loading_older, &g.fold)
    }

    /// Request one older page of transcript history (`OP_TRANSCRIPT { tail: true, until: first_at }`).
    /// No-op when `control_sock` is unavailable, already loading, or `!has_more_history`.
    pub fn request_older_page(&self) {
        if self.shared.control_sock.is_none() || self.shared.stopped.load(Ordering::SeqCst) {
            return;
        }
        let req = {
            let mut g = self.shared.data();
            if g.loading_older || !g.fold.has_more_history {
                return;
            }
            let until = g.fold.first_at.unwrap_or(TRANSCRIPT_OFFSET_NONE);
            if until == 0 {
                g.fold.has_more_history = false;
                g.fold.generation = g.fold.generation.wrapping_add(1);
                drop(g);
                (self.shared.wake)();
                return;
            }
            g.loading_older = true;
            OlderPageReq {
                until,
                session_token: g.fold.session_token.clone(),
            }
        };

        // Ensure the condvar-parked pager thread is running before signaling.
        {
            let mut pt = self.pager_thread.lock().unwrap_or_else(|e| e.into_inner());
            if self.shared.stopped.load(Ordering::SeqCst) {
                self.shared.data().loading_older = false;
                return;
            }
            if pt.is_none() {
                let s = Arc::clone(&self.shared);
                match thread::Builder::new()
                    .name("fleet-tx-page".into())
                    .spawn(move || run_pager_worker(&s))
                {
                    Ok(h) => *pt = Some(h),
                    Err(e) => {
                        log::warn!("fleet-client: spawning transcript pager thread: {e}");
                        self.shared.data().loading_older = false;
                        (self.shared.wake)();
                        return;
                    }
                }
            }
        }

        {
            let mut slot = self
                .shared
                .pager_req
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            *slot = Some(req);
            self.shared.pager_cv.notify_one();
        }
        (self.shared.wake)();
    }

    /// Stop the background follower threads promptly and join them cleanly.
    pub fn stop(&self) {
        self.shared.stopped.store(true, Ordering::SeqCst);

        if let Some(s) = self
            .shared
            .active_stream
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .take()
        {
            let _ = s.shutdown(Shutdown::Both);
        }
        if let Some(s) = self
            .shared
            .active_control
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .take()
        {
            let _ = s.shutdown(Shutdown::Both);
        }
        if let Some(w) = self
            .shared
            .watcher_wake
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .take()
        {
            w.trigger();
        }
        {
            let mut slot = self
                .shared
                .pager_req
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            *slot = None;
            self.shared.pager_cv.notify_all();
        }

        let current_tid = thread::current().id();
        if let Some(h) = self
            .stream_thread
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .take()
        {
            if h.thread().id() != current_tid {
                let _ = h.join();
            }
        }
        if let Some(h) = self
            .pager_thread
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .take()
        {
            if h.thread().id() != current_tid {
                let _ = h.join();
            }
        }
    }
}

impl Drop for TranscriptFollower {
    fn drop(&mut self) {
        self.stop();
    }
}

// ── Wire envelopes for `stream.sock` ────────────────────────────────────────

#[derive(Serialize)]
struct StreamDialReq<'a> {
    op: &'static str,
    host: &'a str,
    service: &'a str,
}

#[derive(Serialize)]
struct WatchLinksReq {
    op: &'static str,
}

#[derive(Deserialize)]
struct StreamOpenReply {
    #[serde(default)]
    ok: bool,
    #[serde(default)]
    code: String,
    #[serde(default)]
    message: String,
}

#[derive(Deserialize)]
#[serde(tag = "ev", rename_all = "snake_case")]
enum LinkFeedEvent {
    Bus { up: bool },
    Link { host: String, up: bool },
}

// ── Stream worker loop ──────────────────────────────────────────────────────

enum SessionOutcome {
    Stopped,
    Ended,
    FatalError(String),
    SessionChanged {
        made_progress: bool,
    },
    BareEof {
        was_live: bool,
        made_progress: bool,
    },
    /// Dial failed because `stream.sock` is absent, refused, or not yet ready.
    SocketUnavailable,
    /// Dial succeeded at `stream.sock`, which answered with a transient link/bus wait code.
    WaitLink {
        code: String,
    },
    /// Local host name was rejected (`no_host`) before discovering `hello.local_host`.
    RetryWithControlHost,
}

fn run_stream_worker(shared: &Shared, mut watcher: SocketWatcher) {
    let service = match shared.target.service() {
        Ok(s) => s,
        Err(msg) => {
            shared.set_error(msg.to_owned());
            return;
        }
    };

    let mut cached_local_host: Option<String> = None;
    let mut probed_control_host = false;
    let mut zero_progress_redials: u32 = 0;
    let mut waited_link_without_progress = false;
    let mut had_live_once = false;

    loop {
        if shared.stopped.load(Ordering::SeqCst) {
            return;
        }

        // Arm the socket watcher BEFORE dialing so any concurrent bind/rename/chmod stays queued.
        watcher.arm();

        let dial_host = resolve_dial_host(
            &shared.target,
            &shared.stream_sock,
            cached_local_host.as_deref(),
        );
        let outcome = run_one_connection(shared, &dial_host, &service, !probed_control_host);
        if shared.stopped.load(Ordering::SeqCst) {
            return;
        }

        match outcome {
            SessionOutcome::Stopped | SessionOutcome::Ended => return,
            SessionOutcome::FatalError(msg) => {
                shared.set_error(msg);
                return;
            }
            SessionOutcome::RetryWithControlHost => {
                probed_control_host = true;
                if let Some(ref cs) = shared.control_sock {
                    if let Some(local) = fetch_local_host_from_control(shared, cs) {
                        cached_local_host = Some(local);
                        continue;
                    }
                }
                shared.set_error(format!(
                    "no_host: local bus rejected dial host {dial_host:?} for {service}"
                ));
                return;
            }
            SessionOutcome::SessionChanged { made_progress } => {
                had_live_once = true;
                if shared.set_state(TranscriptFollowState::Reconnecting) {
                    (shared.wake)();
                }
                if made_progress || zero_progress_redials < 1 {
                    if !made_progress {
                        zero_progress_redials += 1;
                    } else {
                        zero_progress_redials = 0;
                    }
                    continue;
                }
                shared
                    .set_error("transcript session changed repeatedly without progress".to_owned());
                return;
            }
            SessionOutcome::BareEof {
                was_live,
                made_progress,
            } => {
                if was_live {
                    had_live_once = true;
                }
                if had_live_once && shared.set_state(TranscriptFollowState::Reconnecting) {
                    (shared.wake)();
                }
                if made_progress {
                    zero_progress_redials = 0;
                    waited_link_without_progress = false;
                    continue;
                }
                if was_live && zero_progress_redials < 1 {
                    zero_progress_redials += 1;
                    continue;
                }
                // For a remote target, allow at most one bounded `watch_links` recovery redial
                // without resetting `zero_progress_redials` (total <= 3 attempts, <= 1 link watch),
                // so an already-up `watch_links` snapshot can never spin into an unbounded redial
                // hot-loop.
                if shared.target.host().is_some()
                    && !waited_link_without_progress
                    && zero_progress_redials < 2
                    && wait_for_link_up(shared, &dial_host, "host_offline")
                {
                    waited_link_without_progress = true;
                    zero_progress_redials += 1;
                    continue;
                }
                if shared.stopped.load(Ordering::SeqCst) {
                    return;
                }
                shared.set_error("transcript stream closed without progress".to_owned());
                return;
            }
            SessionOutcome::WaitLink { code } => {
                if shared.set_state(TranscriptFollowState::Reconnecting) {
                    (shared.wake)();
                }
                if wait_for_link_up(shared, &dial_host, &code) {
                    zero_progress_redials = 0;
                    waited_link_without_progress = false;
                    continue;
                }
                if shared.stopped.load(Ordering::SeqCst) {
                    return;
                }
            }
            SessionOutcome::SocketUnavailable => {
                if had_live_once && shared.set_state(TranscriptFollowState::Reconnecting) {
                    (shared.wake)();
                }
            }
        }

        // Park strictly event-driven in `SocketWatcher` (`inotify`/`kqueue`) until `stream.sock`
        // appears, is replaced, or is `chmod`ed after listen — or until `stop()` closes the pipe.
        match watcher.wait() {
            WatchEvent::Closed => return,
            WatchEvent::Changed | WatchEvent::Woken => {
                zero_progress_redials = 0;
                waited_link_without_progress = false;
            }
        }
    }
}

fn build_start_frame(shared: &Shared) -> (TranscriptStreamStart, i64, i64, String) {
    let g = shared.data();
    let last_at = g.fold.last_at;
    let last_seq = g.fold.last_seq;
    let token = g.fold.session_token.clone();
    let start = if last_at >= 0 && !token.is_empty() {
        TranscriptStreamStart {
            from: last_at,
            from_seq: last_seq,
            tail: false,
            max_bytes: 0,
            session_id: String::new(),
            session_token: token.clone(),
            talk: false,
            results: "whole".to_owned(),
            requests: false,
        }
    } else {
        TranscriptStreamStart {
            from: TRANSCRIPT_OFFSET_NONE,
            from_seq: TRANSCRIPT_OFFSET_NONE,
            tail: true,
            max_bytes: 0,
            session_id: String::new(),
            session_token: String::new(),
            talk: false,
            results: "whole".to_owned(),
            requests: false,
        }
    };
    (start, last_at, last_seq, token)
}

fn run_one_connection(
    shared: &Shared,
    host: &str,
    service: &str,
    allow_local_host_retry: bool,
) -> SessionOutcome {
    let sock = match connect_verified_socket(&shared.stream_sock) {
        Ok(s) => s,
        Err(_) => return SessionOutcome::SocketUnavailable,
    };
    if !shared.register_active_stream(&sock) {
        return SessionOutcome::Stopped;
    }

    let outcome = run_connected_stream(shared, sock, host, service, allow_local_host_retry);
    shared.clear_active_stream();
    outcome
}

fn run_connected_stream(
    shared: &Shared,
    mut sock: UnixStream,
    host: &str,
    service: &str,
    allow_local_host_retry: bool,
) -> SessionOutcome {
    let _ = configure_nosigpipe_fd(sock.as_raw_fd());
    let _ = sock.set_write_timeout(Some(WRITE_TIMEOUT));

    let (start, prev_last_at, prev_last_seq, prev_token) = build_start_frame(shared);

    // Pipeline the `dial` header and `TranscriptStreamStart` in one write (matches `rmuxai`'s
    // `dial_stream_sock_with_pipeline`, avoids an extra round trip, and works seamlessly with
    // `FakeBus` and sequential mock listeners alike).
    let mut preamble = match serde_json::to_vec(&StreamDialReq {
        op: "dial",
        host,
        service,
    }) {
        Ok(v) => v,
        Err(e) => return SessionOutcome::FatalError(format!("encoding stream dial: {e}")),
    };
    preamble.push(b'\n');
    match serde_json::to_vec(&start) {
        Ok(start_bytes) => {
            preamble.extend_from_slice(&start_bytes);
            preamble.push(b'\n');
        }
        Err(e) => return SessionOutcome::FatalError(format!("encoding transcript start: {e}")),
    }

    if sock.write_all(&preamble).is_err() {
        if shared.stopped.load(Ordering::SeqCst) {
            return SessionOutcome::Stopped;
        }
        return SessionOutcome::SocketUnavailable;
    }

    let mut reader = BufReader::new(sock);
    let mut line_buf = Vec::with_capacity(512);

    // 1. Read the 1-line JSON dial ack (`{"ok":true}` or structured refusal).
    let ack_line = match read_ndjson_line(&mut reader, &mut line_buf, MAX_WATCH_LINE) {
        Ok(Some(bytes)) => bytes,
        Ok(None) | Err(_) => {
            return if shared.stopped.load(Ordering::SeqCst) {
                SessionOutcome::Stopped
            } else {
                SessionOutcome::BareEof {
                    was_live: false,
                    made_progress: false,
                }
            };
        }
    };

    let ack: StreamOpenReply = match serde_json::from_slice(ack_line) {
        Ok(r) => r,
        Err(e) => {
            return SessionOutcome::FatalError(format!("invalid stream.sock dial reply: {e}"));
        }
    };
    if !ack.ok {
        let code = ack.code.trim().to_ascii_lowercase();
        let msg = ack.message.trim();
        if code == "no_host"
            && shared.target.host().is_none()
            && allow_local_host_retry
            && shared.control_sock.is_some()
        {
            return SessionOutcome::RetryWithControlHost;
        }
        if matches!(code.as_str(), "bus_down" | "host_offline" | "not_ready") {
            return SessionOutcome::WaitLink { code };
        }
        let formatted = if code.is_empty() {
            if msg.is_empty() {
                "stream dial refused".to_owned()
            } else {
                msg.to_owned()
            }
        } else if msg.is_empty() {
            code
        } else {
            format!("{code}: {msg}")
        };
        return SessionOutcome::FatalError(formatted);
    }

    // Dial succeeded: enter `Live` and drop any unconfirmed provisional replies before replay.
    {
        let mut g = shared.data();
        let _ = g.fold.drop_provisional_entries();
        g.state = TranscriptFollowState::Live;
    }
    (shared.wake)();

    // 2. Read NDJSON `TranscriptStreamFrame` lines until EOF or terminal frame.
    loop {
        if shared.stopped.load(Ordering::SeqCst) {
            return SessionOutcome::Stopped;
        }
        let line = match read_ndjson_line(&mut reader, &mut line_buf, MAX_STREAM_LINE) {
            Ok(Some(bytes)) => bytes,
            Ok(None) | Err(_) => {
                if shared.stopped.load(Ordering::SeqCst) {
                    return SessionOutcome::Stopped;
                }
                let made_progress = {
                    let g = shared.data();
                    g.fold.last_at != prev_last_at
                        || g.fold.last_seq != prev_last_seq
                        || g.fold.session_token != prev_token
                };
                return SessionOutcome::BareEof {
                    was_live: true,
                    made_progress,
                };
            }
        };

        let frame: TranscriptStreamFrame = match serde_json::from_slice(line) {
            Ok(f) => f,
            Err(e) => {
                log::warn!("fleet-client: skipping invalid transcript stream frame: {e}");
                continue;
            }
        };

        enum Action {
            Continue(bool),
            SessionChanged { made_progress: bool },
            Terminal,
        }

        let action = {
            let mut g = shared.data();
            let changed = g.fold.apply_frame(&frame);
            match &frame {
                TranscriptStreamFrame::End(_) => {
                    g.state = TranscriptFollowState::Ended;
                    Action::Terminal
                }
                TranscriptStreamFrame::Error(_) => {
                    let msg = g
                        .fold
                        .last_error
                        .clone()
                        .unwrap_or_else(|| "transcript stream error".to_owned());
                    g.state = TranscriptFollowState::Error(msg);
                    Action::Terminal
                }
                TranscriptStreamFrame::SessionChanged(_) => {
                    let made_progress = prev_last_at >= 0 || g.fold.session_token != prev_token;
                    Action::SessionChanged { made_progress }
                }
                _ => Action::Continue(changed),
            }
        };

        match action {
            Action::Continue(true) => (shared.wake)(),
            Action::Continue(false) => {}
            Action::SessionChanged { made_progress } => {
                (shared.wake)();
                return SessionOutcome::SessionChanged { made_progress };
            }
            Action::Terminal => {
                (shared.wake)();
                return SessionOutcome::Ended;
            }
        }
    }
}

/// Waits strictly event-driven on `stream.sock`'s `watch_links` stream until either the local bus
/// reports `up: true` (for `bus_down`) or `target_host` reports `up: true` (for `host_offline` /
/// `not_ready`). Returns `true` when ready to redial, `false` on EOF or stop.
fn wait_for_link_up(shared: &Shared, target_host: &str, code: &str) -> bool {
    let mut sock = match connect_verified_socket(&shared.stream_sock) {
        Ok(s) => s,
        Err(_) => return false,
    };
    if !shared.register_active_stream(&sock) {
        return false;
    }
    let _ = configure_nosigpipe_fd(sock.as_raw_fd());
    let _ = sock.set_write_timeout(Some(WRITE_TIMEOUT));

    let Ok(mut line) = serde_json::to_vec(&WatchLinksReq { op: "watch_links" }) else {
        shared.clear_active_stream();
        return false;
    };
    line.push(b'\n');
    if sock.write_all(&line).is_err() {
        shared.clear_active_stream();
        return false;
    }

    let mut reader = BufReader::new(sock);
    let mut buf = Vec::with_capacity(256);
    let waiting_bus = code == "bus_down";
    let mut ready = false;
    while !shared.stopped.load(Ordering::SeqCst) {
        match read_ndjson_line(&mut reader, &mut buf, MAX_WATCH_LINE) {
            Ok(Some(bytes)) => match serde_json::from_slice::<LinkFeedEvent>(bytes) {
                Ok(LinkFeedEvent::Bus { up: true }) if waiting_bus => {
                    ready = true;
                    break;
                }
                Ok(LinkFeedEvent::Link { host, up: true })
                    if !waiting_bus && host.eq_ignore_ascii_case(target_host) =>
                {
                    ready = true;
                    break;
                }
                _ => {}
            },
            Ok(None) | Err(_) => break,
        }
    }
    shared.clear_active_stream();
    ready && !shared.stopped.load(Ordering::SeqCst)
}

// ── Backward history pager worker (`OP_TRANSCRIPT` over `control.sock`) ─────

fn run_pager_worker(shared: &Shared) {
    loop {
        let req = {
            let mut slot = shared.pager_req.lock().unwrap_or_else(|e| e.into_inner());
            loop {
                if shared.stopped.load(Ordering::SeqCst) {
                    return;
                }
                if let Some(req) = slot.take() {
                    break req;
                }
                slot = shared
                    .pager_cv
                    .wait(slot)
                    .unwrap_or_else(|e| e.into_inner());
            }
        };

        let Some(ref control_sock) = shared.control_sock else {
            finish_older_page_error(shared);
            continue;
        };

        match fetch_older_page(shared, control_sock, &req) {
            Ok(resp) => {
                if shared.stopped.load(Ordering::SeqCst) {
                    return;
                }
                {
                    let mut g = shared.data();
                    // Discard stale response if the live stream switched sessions while in flight.
                    let same_session = req.session_token.is_empty()
                        || g.fold.session_token.is_empty()
                        || token_generation(&req.session_token)
                            == token_generation(&g.fold.session_token);
                    if same_session && !resp.session_changed {
                        let maps: Vec<Map<String, Value>> = resp
                            .events
                            .into_iter()
                            .filter_map(|v| match v {
                                Value::Object(m) => Some(m),
                                _ => None,
                            })
                            .collect();
                        let page_first_at = (resp.first_at >= 0).then_some(resp.first_at);
                        let _ = g
                            .fold
                            .prepend_history_page(&maps, page_first_at, resp.has_earlier);
                    }
                    g.loading_older = false;
                }
                (shared.wake)();
            }
            Err(err) => {
                if shared.stopped.load(Ordering::SeqCst) {
                    return;
                }
                log::warn!("fleet-client: older transcript page fetch failed: {err}");
                finish_older_page_error(shared);
            }
        }
    }
}

fn finish_older_page_error(shared: &Shared) {
    {
        let mut g = shared.data();
        g.loading_older = false;
    }
    (shared.wake)();
}

fn fetch_older_page(
    shared: &Shared,
    control_sock: &Path,
    req: &OlderPageReq,
) -> Result<TranscriptResponse, String> {
    let mut sock = connect_verified_socket(control_sock)?;
    if !shared.register_active_control(&sock) {
        return Err("stopped".to_owned());
    }
    let result = fetch_older_page_on_sock(shared, &mut sock, req);
    shared.clear_active_control();
    result
}

fn fetch_older_page_on_sock(
    shared: &Shared,
    sock: &mut UnixStream,
    req: &OlderPageReq,
) -> Result<TranscriptResponse, String> {
    let _ = configure_nosigpipe_fd(sock.as_raw_fd());
    let _ = sock.set_write_timeout(Some(WRITE_TIMEOUT));

    let (agent, session_id) = match &shared.target {
        TranscriptTarget::Agent { name, .. } => (name.trim().to_owned(), String::new()),
        TranscriptTarget::Session { session_id, .. } => {
            (String::new(), session_id.trim().to_owned())
        }
    };
    let rpc_target = shared.target.host().unwrap_or("").to_owned();
    let tx_req = TranscriptRequest {
        agent,
        session_id,
        from: TRANSCRIPT_OFFSET_NONE,
        from_seq: TRANSCRIPT_OFFSET_NONE,
        until: req.until,
        tail: true,
        max_bytes: DEFAULT_TRANSCRIPT_MAX_BYTES,
        talk: false,
        results: "whole".to_owned(),
        requests: false,
        session_token: req.session_token.clone(),
    };
    let payload =
        serde_json::to_value(&tx_req).map_err(|e| format!("encoding OP_TRANSCRIPT: {e}"))?;
    let ctrl_req = ControlRequest {
        id: 1,
        op: ControlOp::Rpc {
            target: rpc_target,
            rpc: OP_TRANSCRIPT.to_owned(),
            payload: Some(payload),
        },
    };
    let mut line =
        serde_json::to_vec(&ctrl_req).map_err(|e| format!("encoding control request: {e}"))?;
    line.push(b'\n');
    let _ = sock.set_read_timeout(Some(std::time::Duration::from_secs(15)));
    sock.write_all(&line)
        .map_err(|e| format!("writing OP_TRANSCRIPT to control.sock: {e}"))?;

    let mut reader = BufReader::new(sock);
    let mut buf = Vec::with_capacity(4096);
    loop {
        match read_ndjson_line(&mut reader, &mut buf, MAX_CONTROL_LINE)? {
            Some(bytes) => match parse_control_line_bytes(bytes) {
                ControlLine::Reply(r) if r.id == 1 => {
                    if !r.ok {
                        return Err(if r.error.is_empty() {
                            "OP_TRANSCRIPT failed".to_owned()
                        } else {
                            r.error
                        });
                    }
                    let raw = r
                        .data
                        .ok_or_else(|| "OP_TRANSCRIPT reply had no data".to_owned())?;
                    return serde_json::from_str::<TranscriptResponse>(raw.get())
                        .map_err(|e| format!("decoding TranscriptResponse: {e}"));
                }
                ControlLine::Closing(c) => {
                    return Err(format!("control.sock closing: {} {}", c.reason, c.message));
                }
                _ => {}
            },
            None => return Err("control.sock closed before OP_TRANSCRIPT reply".to_owned()),
        }
    }
}

/// One-shot `hello` query on `control.sock` used only when `target.host` is `None` and the bus
/// rejected our machine-hostname guess with `no_host`. Runs on `stream_thread` while no stream is
/// open, so it uses `active_stream` to avoid contending with `pager_thread`'s `active_control`.
fn fetch_local_host_from_control(shared: &Shared, control_sock: &Path) -> Option<String> {
    let mut sock = connect_verified_socket(control_sock).ok()?;
    if !shared.register_active_stream(&sock) {
        return None;
    }
    let _ = configure_nosigpipe_fd(sock.as_raw_fd());
    let _ = sock.set_write_timeout(Some(WRITE_TIMEOUT));

    let req = ControlRequest {
        id: 1,
        op: ControlOp::Hello {
            client: "fleet-tx-stream".to_owned(),
        },
    };
    let mut line = serde_json::to_vec(&req).ok()?;
    line.push(b'\n');
    if sock.write_all(&line).is_err() {
        shared.clear_active_stream();
        return None;
    }

    let mut reader = BufReader::new(sock);
    let mut buf = Vec::with_capacity(512);
    let found = loop {
        match read_ndjson_line(&mut reader, &mut buf, MAX_CONTROL_LINE) {
            Ok(Some(bytes)) => match parse_control_line_bytes(bytes) {
                ControlLine::Reply(r) if r.id == 1 => {
                    break r
                        .data
                        .and_then(|d| serde_json::from_str::<ControlHelloData>(d.get()).ok())
                        .map(|h| h.local_host)
                        .filter(|h| !h.is_empty());
                }
                ControlLine::Closing(_) => break None,
                _ => {}
            },
            Ok(None) | Err(_) => break None,
        }
    };
    shared.clear_active_stream();
    found
}

// ── Shared socket security & bounded NDJSON reading ─────────────────────────

fn resolve_dial_host(
    target: &TranscriptTarget,
    stream_sock: &Path,
    cached_local: Option<&str>,
) -> String {
    if let Some(explicit) = target.host() {
        return explicit.to_owned();
    }
    if let Some(cached) = cached_local.filter(|s| !s.is_empty()) {
        return cached.to_owned();
    }
    // `rmuxai` writes `<bus_dir>/host` beside `stream.sock` with its exact canonical `own_host`.
    // Verify parent dir ownership + regular file metadata + bounded 256 B read so an untrusted
    // sibling or FIFO can never hang shutdown.
    let host_path = stream_sock.with_file_name("host");
    if check_socket_parent(&host_path, current_uid()).is_ok() {
        if let Ok(meta) = std::fs::symlink_metadata(&host_path) {
            if meta.file_type().is_file() {
                if let Ok(file) = std::fs::File::open(&host_path) {
                    let mut raw = String::new();
                    if file.take(256).read_to_string(&mut raw).is_ok() {
                        let trimmed = raw.trim();
                        if !trimmed.is_empty() && trimmed.len() <= 128 && !trimmed.contains('\n') {
                            return trimmed.to_owned();
                        }
                    }
                }
            }
        }
    }
    local_machine_hostname().unwrap_or("").to_owned()
}

fn connect_verified_socket(path: &Path) -> Result<UnixStream, String> {
    let uid = current_uid();
    check_socket_parent(path, uid).map_err(|e| format!("{}: {e}", path.display()))?;
    let sock = UnixStream::connect(path).map_err(|e| format!("{}: {e}", path.display()))?;
    if let Err(e) = verify_peer_uid(&sock, uid) {
        let _ = sock.shutdown(Shutdown::Both);
        return Err(format!("{}: {e}", path.display()));
    }
    Ok(sock)
}

/// Reads one non-blank `\n`-terminated NDJSON line up to `max_bytes`; returns `Ok(None)` on EOF.
fn read_ndjson_line<'a, R: BufRead>(
    reader: &mut R,
    buf: &'a mut Vec<u8>,
    max_bytes: u64,
) -> Result<Option<&'a [u8]>, String> {
    loop {
        buf.clear();
        let n = reader
            .by_ref()
            .take(max_bytes)
            .read_until(b'\n', buf)
            .map_err(|e| format!("reading socket line: {e}"))?;
        if n == 0 {
            return Ok(None);
        }
        if buf.last() != Some(&b'\n') {
            if n as u64 >= max_bytes {
                return Err(format!("socket line exceeded {} bytes", max_bytes - 1));
            }
            // EOF mid-line.
            return Ok(None);
        }
        buf.pop();
        if buf.last() == Some(&b'\r') {
            buf.pop();
        }
        if buf.iter().all(u8::is_ascii_whitespace) {
            continue;
        }
        return Ok(Some(buf.as_slice()));
    }
}

#[cfg(test)]
mod tests {
    use std::fs;
    use std::io::BufReader;
    use std::os::unix::fs::PermissionsExt as _;
    use std::os::unix::net::UnixListener;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::{mpsc, Arc, Condvar, Mutex};
    use std::time::{Duration, Instant};

    use agent_wire::{
        ControlOp, ControlRequest, TranscriptResponse, TranscriptSession, TranscriptStreamEnd,
        TranscriptStreamFrame, TranscriptStreamSession,
    };
    use serde_json::{json, Value};

    use super::*;
    use crate::fake_bus::{FakeBus, CEILING};
    use crate::transcript_fold::{FoldEntryKind, FoldToolCategory, FoldToolStatus};

    static TMP_SEQ: AtomicUsize = AtomicUsize::new(0);

    struct ScratchDir(PathBuf);

    impl ScratchDir {
        fn new(tag: &str) -> Self {
            let dir = PathBuf::from(format!(
                "/tmp/ftxs-{tag}-{}-{}",
                std::process::id(),
                TMP_SEQ.fetch_add(1, Ordering::SeqCst)
            ));
            let _ = fs::remove_dir_all(&dir);
            fs::create_dir_all(&dir).unwrap();
            fs::set_permissions(&dir, fs::Permissions::from_mode(0o700)).unwrap();
            Self(dir)
        }
    }

    impl Drop for ScratchDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    struct WakeSignal {
        count: Mutex<usize>,
        cv: Condvar,
    }

    impl WakeSignal {
        fn new() -> (Arc<Self>, Wake) {
            let sig = Arc::new(Self {
                count: Mutex::new(0),
                cv: Condvar::new(),
            });
            let s = Arc::clone(&sig);
            let wake: Wake = Arc::new(move || {
                let mut n = s.count.lock().unwrap();
                *n += 1;
                s.cv.notify_all();
            });
            (sig, wake)
        }

        fn wait_until(&self, what: &str, pred: impl Fn() -> bool) {
            let deadline = Instant::now() + CEILING;
            let mut n = self.count.lock().unwrap();
            loop {
                if pred() {
                    return;
                }
                let rem = deadline.saturating_duration_since(Instant::now());
                assert!(!rem.is_zero(), "timed out waiting for {what}");
                n = self.cv.wait_timeout(n, rem).unwrap().0;
            }
        }

        fn count(&self) -> usize {
            *self.count.lock().unwrap()
        }
    }

    fn bind_sock(path: &Path) -> UnixListener {
        let _ = fs::remove_file(path);
        let l = UnixListener::bind(path).unwrap();
        fs::set_permissions(path, fs::Permissions::from_mode(0o600)).unwrap();
        l
    }

    #[test]
    fn live_stream_reconnect_resumes_gaplessly_with_zero_duplicates_and_clean_drop() {
        let mut bus = FakeBus::start("box1");
        let (sig, wake) = WakeSignal::new();

        let follower = TranscriptFollower::start(
            bus.stream_path(),
            Some(bus.control_path()),
            TranscriptTarget::Agent {
                name: "worker".into(),
                host: Some("box1".into()),
            },
            wake,
        );

        bus.wait_dials(1);
        let d1 = bus.dials().remove(0);
        assert_eq!(d1.host, "box1");
        assert_eq!(d1.service, "transcript/worker");
        assert_eq!(d1.start["tail"], json!(true));
        assert_eq!(d1.start["results"], json!("whole"));

        sig.wait_until("Live state", || {
            follower.status().0 == TranscriptFollowState::Live
        });
        assert!(sig.count() >= 1);

        // Send initial session + 2 events on connection 1.
        bus.stream_send(
            "worker",
            &TranscriptStreamFrame::Session(TranscriptStreamSession {
                session: TranscriptSession {
                    session_id: "sess-live".into(),
                    harness: "claude".into(),
                    ..TranscriptSession::default()
                },
                session_token: "tok-1@64".into(),
                scrubbed: true,
                first_at: 100,
                has_earlier: true,
            }),
        );
        bus.stream_send(
            "worker",
            &TranscriptStreamFrame::Event(
                json!({
                    "id": "p1",
                    "at": 100,
                    "seq": 0,
                    "kind": "prompt",
                    "prompt": { "text": "check status", "origin": "human" }
                })
                .as_object()
                .unwrap()
                .clone(),
            ),
        );
        bus.stream_send(
            "worker",
            &TranscriptStreamFrame::Event(
                json!({
                    "id": "t1",
                    "at": 200,
                    "seq": 1,
                    "kind": "tool",
                    "tool": { "name": "Read", "action": "read", "target": "README.md" }
                })
                .as_object()
                .unwrap()
                .clone(),
            ),
        );

        sig.wait_until("2 initial entries", || {
            follower.with_fold(|_, _, f| f.entries.len() == 2)
        });
        assert_eq!(
            follower.with_fold(|_, _, f| (f.last_at, f.last_seq, f.session_token.clone())),
            (200, 1, "tok-1@64".to_owned())
        );

        // Drop connection 1 (bare EOF): follower must reconnect immediately with exact resume
        // cursor `(from: 200, from_seq: 1, session_token: "tok-1@64")` and `tail: false`.
        bus.stream_close("worker");
        bus.wait_dials(2);
        let d2 = bus.dials().remove(1);
        assert_eq!(d2.service, "transcript/worker");
        assert_eq!(d2.start["from"], json!(200));
        assert_eq!(d2.start["from_seq"], json!(1));
        assert_eq!(d2.start["session_token"], json!("tok-1@64"));
        assert!(d2.start.get("tail").is_none() || d2.start["tail"] == json!(false));

        sig.wait_until("reconnected Live", || {
            follower.status().0 == TranscriptFollowState::Live
        });

        // Replay duplicate (200, 1) plus a tool result update (250, 2) and reply (300, 3).
        bus.stream_send(
            "worker",
            &TranscriptStreamFrame::Event(
                json!({
                    "id": "t1",
                    "at": 200,
                    "seq": 1,
                    "kind": "tool",
                    "tool": { "name": "Read", "action": "read", "target": "README.md" }
                })
                .as_object()
                .unwrap()
                .clone(),
            ),
        );
        bus.stream_send(
            "worker",
            &TranscriptStreamFrame::Event(
                json!({
                    "id": "t1",
                    "op": "update",
                    "at": 250,
                    "seq": 2,
                    "kind": "tool",
                    "tool": { "result": { "status": "ok", "output": "readme contents" } }
                })
                .as_object()
                .unwrap()
                .clone(),
            ),
        );
        bus.stream_send(
            "worker",
            &TranscriptStreamFrame::Event(
                json!({
                    "id": "s1",
                    "at": 300,
                    "seq": 3,
                    "kind": "say",
                    "say": { "text": "Looks good." }
                })
                .as_object()
                .unwrap()
                .clone(),
            ),
        );

        sig.wait_until("3 entries after reconnect", || {
            follower.with_fold(|_, _, f| f.entries.len() == 3)
        });
        follower.with_fold(|state, loading, fold| {
            assert_eq!(*state, TranscriptFollowState::Live);
            assert!(!loading);
            assert_eq!(fold.entries.len(), 3);
            match &fold.entries[1].kind {
                FoldEntryKind::ToolGroup { category, calls } => {
                    assert_eq!(*category, FoldToolCategory::Read);
                    assert_eq!(
                        calls.len(),
                        1,
                        "reconnect duplicate must not duplicate tool call"
                    );
                    assert_eq!(calls[0].status, FoldToolStatus::Ok);
                    assert_eq!(calls[0].output.as_deref(), Some("readme contents"));
                }
                other => panic!("expected ToolGroup, got {other:?}"),
            }
        });

        // Bus outage + recovery via SocketWatcher (zero timers).
        bus.go_down();
        sig.wait_until("Reconnecting after bus down", || {
            follower.status().0 == TranscriptFollowState::Reconnecting
        });
        bus.come_up();
        bus.wait_dials(3);
        let d3 = bus.dials().remove(2);
        assert_eq!(d3.start["from"], json!(300));
        assert_eq!(d3.start["from_seq"], json!(3));

        // Drop joins worker thread promptly with zero hang.
        let started = Instant::now();
        drop(follower);
        assert!(
            started.elapsed() < Duration::from_secs(2),
            "Drop took too long: {:?}",
            started.elapsed()
        );
    }

    #[test]
    fn request_older_page_fetches_op_transcript_from_control_sock_and_prepends_cleanly() {
        let dir = ScratchDir::new("older");
        let stream_path = dir.0.join("stream.sock");
        let control_path = dir.0.join("control.sock");
        let stream_listener = bind_sock(&stream_path);
        let control_listener = bind_sock(&control_path);

        let (hold_tx, hold_rx) = mpsc::channel::<()>();
        let stream_srv = thread::spawn(move || {
            let (mut s, _) = stream_listener.accept().unwrap();
            let mut r = BufReader::new(s.try_clone().unwrap());
            let mut dial_line = String::new();
            let mut start_line = String::new();
            r.read_line(&mut dial_line).unwrap();
            r.read_line(&mut start_line).unwrap();
            let dial: Value = serde_json::from_str(&dial_line).unwrap();
            assert_eq!(dial["op"], "dial");
            assert_eq!(dial["service"], "transcript-session/claude:abc-123");
            s.write_all(b"{\"ok\":true}\n").unwrap();

            let sess = TranscriptStreamFrame::Session(TranscriptStreamSession {
                session: TranscriptSession {
                    session_id: "abc-123".into(),
                    harness: "claude".into(),
                    ..TranscriptSession::default()
                },
                session_token: "gen1@1000".into(),
                scrubbed: true,
                first_at: 4096,
                has_earlier: true,
            });
            let ev = TranscriptStreamFrame::Event(
                json!({
                    "id": "call_live",
                    "op": "update",
                    "at": 4096,
                    "seq": 0,
                    "kind": "tool",
                    "tool": { "result": { "status": "ok", "output": "fresh live output" } }
                })
                .as_object()
                .unwrap()
                .clone(),
            );
            for frame in [&sess, &ev] {
                let mut line = serde_json::to_vec(frame).unwrap();
                line.push(b'\n');
                s.write_all(&line).unwrap();
            }
            let _ = hold_rx.recv();
        });

        let (req_tx, req_rx) = mpsc::channel::<Value>();
        let control_srv = thread::spawn(move || {
            let (mut c, _) = control_listener.accept().unwrap();
            let mut r = BufReader::new(c.try_clone().unwrap());
            let mut line = String::new();
            r.read_line(&mut line).unwrap();
            let req: ControlRequest = serde_json::from_str(&line).unwrap();
            match req.op {
                ControlOp::Rpc {
                    target,
                    rpc,
                    payload,
                } => {
                    assert_eq!(target, "peer1");
                    assert_eq!(rpc, OP_TRANSCRIPT);
                    req_tx.send(payload.unwrap()).unwrap();
                }
                other => panic!("unexpected control op: {other:?}"),
            }
            let page = TranscriptResponse {
                session: TranscriptSession {
                    session_id: "abc-123".into(),
                    harness: "claude".into(),
                    ..TranscriptSession::default()
                },
                events: vec![
                    json!({
                        "id": "older_prompt",
                        "at": 512,
                        "seq": 0,
                        "kind": "prompt",
                        "prompt": { "text": "older question", "origin": "human" }
                    }),
                    json!({
                        "id": "call_live",
                        "op": "add",
                        "at": 1024,
                        "seq": 1,
                        "kind": "tool",
                        "tool": {
                            "name": "Bash",
                            "action": "bash",
                            "detail": "cargo test",
                            "result": { "status": "pending" }
                        }
                    }),
                ],
                first_at: 512,
                has_earlier: false,
                session_token: "gen1@1000".into(),
                scrubbed: true,
                ..TranscriptResponse::default()
            };
            let reply = json!({
                "id": req.id,
                "ok": true,
                "data": page,
            });
            let mut out = serde_json::to_vec(&reply).unwrap();
            out.push(b'\n');
            c.write_all(&out).unwrap();
        });

        let (sig, wake) = WakeSignal::new();
        let follower = TranscriptFollower::start(
            stream_path,
            Some(control_path),
            TranscriptTarget::Session {
                session_id: "claude:abc-123".into(),
                host: Some("peer1".into()),
            },
            wake,
        );

        sig.wait_until("initial tail loaded", || {
            follower.with_fold(|st, _, f| {
                *st == TranscriptFollowState::Live && f.entries.len() == 1 && f.has_more_history
            })
        });

        follower.request_older_page();
        let rpc_payload = req_rx.recv_timeout(CEILING).unwrap();
        assert_eq!(rpc_payload["session_id"], "claude:abc-123");
        assert_eq!(rpc_payload["tail"], true);
        assert_eq!(rpc_payload["until"], 4096);
        assert_eq!(rpc_payload["results"], "whole");
        assert_eq!(rpc_payload["session_token"], "gen1@1000");

        sig.wait_until("older page prepended", || {
            follower.with_fold(|_, loading, f| !loading && f.entries.len() == 2)
        });

        follower.with_fold(|_, loading, fold| {
            assert!(!loading);
            assert!(!fold.has_more_history);
            assert_eq!(fold.first_at, Some(512));
            assert!(matches!(
                &fold.entries[0].kind,
                FoldEntryKind::UserPrompt { text, .. } if text == "older question"
            ));
            match &fold.entries[1].kind {
                FoldEntryKind::ToolGroup { category, calls } => {
                    assert_eq!(*category, FoldToolCategory::Command);
                    assert_eq!(calls.len(), 1);
                    assert_eq!(calls[0].call_id, "call_live");
                    assert_eq!(calls[0].detail, "cargo test");
                    assert_eq!(calls[0].status, FoldToolStatus::Ok);
                    assert_eq!(calls[0].output.as_deref(), Some("fresh live output"));
                }
                other => panic!("expected merged Command ToolGroup, got {other:?}"),
            }
        });

        follower.stop();
        let _ = hold_tx.send(());
        stream_srv.join().unwrap();
        control_srv.join().unwrap();
    }

    #[test]
    fn terminal_end_frame_transitions_to_ended_and_stops_reconnecting() {
        let bus = FakeBus::start("box1");
        let (sig, wake) = WakeSignal::new();

        let follower = TranscriptFollower::start(
            bus.stream_path(),
            None,
            TranscriptTarget::Agent {
                name: "finisher".into(),
                host: Some("box1".into()),
            },
            wake,
        );

        bus.wait_dials(1);
        sig.wait_until("Live", || {
            follower.status().0 == TranscriptFollowState::Live
        });

        bus.stream_send(
            "finisher",
            &TranscriptStreamFrame::End(TranscriptStreamEnd {
                reason: "quit".into(),
            }),
        );
        sig.wait_until("Ended", || {
            follower.status().0 == TranscriptFollowState::Ended
        });
        follower.with_fold(|st, _, fold| {
            assert_eq!(*st, TranscriptFollowState::Ended);
            assert!(fold.ended);
            assert_eq!(fold.end_reason.as_deref(), Some("quit"));
        });
        assert_eq!(bus.dials().len(), 1);
        follower.stop();
    }

    #[test]
    fn session_changed_resets_fold_and_redials_tail_cleanly() {
        let bus = FakeBus::start("box1");
        let (sig, wake) = WakeSignal::new();

        let follower = TranscriptFollower::start(
            bus.stream_path(),
            None,
            TranscriptTarget::Agent {
                name: "switcher".into(),
                host: Some("box1".into()),
            },
            wake,
        );

        bus.wait_dials(1);
        sig.wait_until("Live 1", || {
            follower.status().0 == TranscriptFollowState::Live
        });
        bus.stream_send(
            "switcher",
            &TranscriptStreamFrame::Session(TranscriptStreamSession {
                session: TranscriptSession {
                    session_id: "s-old".into(),
                    harness: "claude".into(),
                    ..TranscriptSession::default()
                },
                session_token: "tok-old".into(),
                scrubbed: true,
                first_at: 0,
                has_earlier: false,
            }),
        );
        bus.stream_send(
            "switcher",
            &TranscriptStreamFrame::Event(
                json!({
                    "id": "old-1",
                    "at": 10,
                    "seq": 0,
                    "kind": "prompt",
                    "prompt": { "text": "before clear" }
                })
                .as_object()
                .unwrap()
                .clone(),
            ),
        );
        sig.wait_until("old entry", || {
            follower.with_fold(|_, _, f| f.entries.len() == 1)
        });

        // Emit SessionChanged and close stream 1 (as rmuxai does on /clear).
        bus.stream_send(
            "switcher",
            &TranscriptStreamFrame::SessionChanged(agent_wire::TranscriptStreamSessionChanged {
                session: TranscriptSession {
                    session_id: "s-new".into(),
                    harness: "claude".into(),
                    ..TranscriptSession::default()
                },
                session_token: "tok-new".into(),
                from: -1,
                scrubbed: true,
            }),
        );
        bus.stream_close("switcher");

        bus.wait_dials(2);
        let d2 = bus.dials().remove(1);
        assert_eq!(d2.start["tail"], json!(true));
        assert!(d2.start.get("from").is_none());

        sig.wait_until("Live 2", || {
            follower.with_fold(|st, _, f| {
                *st == TranscriptFollowState::Live
                    && f.session_id == "s-new"
                    && f.entries.is_empty()
            })
        });

        bus.stream_send(
            "switcher",
            &TranscriptStreamFrame::Event(
                json!({
                    "id": "new-1",
                    "at": 0,
                    "seq": 0,
                    "kind": "prompt",
                    "prompt": { "text": "after clear" }
                })
                .as_object()
                .unwrap()
                .clone(),
            ),
        );
        sig.wait_until("new entry", || {
            follower.with_fold(|_, _, f| f.entries.len() == 1)
        });
        follower.with_fold(|_, _, f| {
            assert!(matches!(
                &f.entries[0].kind,
                FoldEntryKind::UserPrompt { text, .. } if text == "after clear"
            ));
        });
        follower.stop();
    }

    #[test]
    fn host_offline_waits_on_watch_links_and_recovers_without_timers() {
        let dir = ScratchDir::new("watchlinks");
        let stream_path = dir.0.join("stream.sock");
        let listener = bind_sock(&stream_path);

        let (bring_up_tx, bring_up_rx) = mpsc::channel::<()>();
        let (watched_tx, watched_rx) = mpsc::channel::<()>();
        let (hold_tx, hold_rx) = mpsc::channel::<()>();

        let srv = thread::spawn(move || {
            // 1. First dial: reject with host_offline.
            let (mut s1, _) = listener.accept().unwrap();
            let mut r1 = BufReader::new(s1.try_clone().unwrap());
            let mut l1 = String::new();
            let mut l2 = String::new();
            r1.read_line(&mut l1).unwrap();
            r1.read_line(&mut l2).unwrap();
            s1.write_all(b"{\"ok\":false,\"code\":\"host_offline\",\"message\":\"peer2 down\"}\n")
                .unwrap();
            drop(s1);

            // 2. Follower opens watch_links; wait for test signal then publish link up.
            let (mut sw, _) = listener.accept().unwrap();
            let mut rw = BufReader::new(sw.try_clone().unwrap());
            let mut wl = String::new();
            rw.read_line(&mut wl).unwrap();
            let req: Value = serde_json::from_str(&wl).unwrap();
            assert_eq!(req["op"], "watch_links");
            sw.write_all(b"{\"ev\":\"bus\",\"up\":true}\n{\"ev\":\"link\",\"host\":\"peer2\",\"up\":false,\"ver\":1}\n")
                .unwrap();
            watched_tx.send(()).unwrap();
            bring_up_rx.recv().unwrap();
            sw.write_all(b"{\"ev\":\"link\",\"host\":\"peer2\",\"up\":true,\"ver\":2}\n")
                .unwrap();
            drop(sw);

            // 3. Follower immediately redials and goes Live.
            let (mut s2, _) = listener.accept().unwrap();
            let mut r2 = BufReader::new(s2.try_clone().unwrap());
            let mut d1 = String::new();
            let mut d2 = String::new();
            r2.read_line(&mut d1).unwrap();
            r2.read_line(&mut d2).unwrap();
            s2.write_all(b"{\"ok\":true}\n").unwrap();
            let ev = TranscriptStreamFrame::Event(
                json!({
                    "id": "recovered",
                    "at": 0,
                    "seq": 0,
                    "kind": "say",
                    "say": { "text": "back online" }
                })
                .as_object()
                .unwrap()
                .clone(),
            );
            let mut out = serde_json::to_vec(&ev).unwrap();
            out.push(b'\n');
            s2.write_all(&out).unwrap();
            let _ = hold_rx.recv();
        });

        let (sig, wake) = WakeSignal::new();
        let follower = TranscriptFollower::start(
            stream_path,
            None,
            TranscriptTarget::Agent {
                name: "remote-a".into(),
                host: Some("peer2".into()),
            },
            wake,
        );

        watched_rx.recv_timeout(CEILING).unwrap();
        assert_eq!(follower.status().0, TranscriptFollowState::Reconnecting);

        bring_up_tx.send(()).unwrap();
        sig.wait_until("recovered live entry", || {
            follower
                .with_fold(|st, _, f| *st == TranscriptFollowState::Live && f.entries.len() == 1)
        });

        follower.stop();
        let _ = hold_tx.send(());
        srv.join().unwrap();
    }

    #[test]
    fn terminal_error_frame_transitions_to_error_state() {
        let bus = FakeBus::start("box1");
        let (sig, wake) = WakeSignal::new();

        let follower = TranscriptFollower::start(
            bus.stream_path(),
            None,
            TranscriptTarget::Agent {
                name: "broken".into(),
                host: Some("box1".into()),
            },
            wake,
        );

        bus.wait_dials(1);
        sig.wait_until("Live", || {
            follower.status().0 == TranscriptFollowState::Live
        });
        bus.stream_send(
            "broken",
            &TranscriptStreamFrame::Error(agent_wire::TranscriptStreamError {
                code: "io".into(),
                message: "disk error".into(),
            }),
        );
        sig.wait_until("Error state", || {
            matches!(follower.status().0, TranscriptFollowState::Error(_))
        });
        assert_eq!(
            follower.status().0,
            TranscriptFollowState::Error("io: disk error".into())
        );
        assert_eq!(bus.dials().len(), 1);
        follower.stop();
    }

    #[test]
    fn absent_stream_socket_connects_event_driven_when_published_and_discovers_local_host() {
        let dir = ScratchDir::new("absent");
        let stream_path = dir.0.join("stream.sock");
        let control_path = dir.0.join("control.sock");

        // Control socket advertises custom local_host "custom-local-box".
        let ctrl_listener = bind_sock(&control_path);
        let ctrl_srv = thread::spawn(move || {
            let (mut c, _) = ctrl_listener.accept().unwrap();
            let mut r = BufReader::new(c.try_clone().unwrap());
            let mut line = String::new();
            r.read_line(&mut line).unwrap();
            let req: ControlRequest = serde_json::from_str(&line).unwrap();
            assert!(matches!(req.op, ControlOp::Hello { .. }));
            let resp = json!({
                "id": req.id,
                "ok": true,
                "data": {
                    "local_host": "custom-local-box",
                    "bus_instance": "i1",
                    "host_ver": 1,
                    "stream_socket": "",
                    "capabilities": ["rpc", "transcript"]
                }
            });
            let mut out = serde_json::to_vec(&resp).unwrap();
            out.push(b'\n');
            c.write_all(&out).unwrap();
        });

        let (sig, wake) = WakeSignal::new();
        let follower = TranscriptFollower::start(
            stream_path.clone(),
            Some(control_path),
            TranscriptTarget::Agent {
                name: "local-agent".into(),
                host: None,
            },
            wake,
        );
        assert_eq!(follower.status().0, TranscriptFollowState::Connecting);

        // Publish stream.sock atomically after follower is already started (SocketWatcher wakes).
        let unpublished = dir.0.join("stream.sock~");
        let stream_listener = bind_sock(&unpublished);
        fs::rename(&unpublished, &stream_path).unwrap();

        let (hold_tx, hold_rx) = mpsc::channel::<()>();
        let stream_srv = thread::spawn(move || {
            // 1. Reject initial hostname guess with `no_host` -> triggers control.sock hello.
            let (mut s1, _) = stream_listener.accept().unwrap();
            let mut r1 = BufReader::new(s1.try_clone().unwrap());
            let mut d1 = String::new();
            let mut st1 = String::new();
            r1.read_line(&mut d1).unwrap();
            r1.read_line(&mut st1).unwrap();
            s1.write_all(b"{\"ok\":false,\"code\":\"no_host\",\"message\":\"unknown host\"}\n")
                .unwrap();
            drop(s1);

            // 2. Follower retries with discovered "custom-local-box".
            let (mut s2, _) = stream_listener.accept().unwrap();
            let mut r2 = BufReader::new(s2.try_clone().unwrap());
            let mut d2 = String::new();
            let mut st2 = String::new();
            r2.read_line(&mut d2).unwrap();
            r2.read_line(&mut st2).unwrap();
            let dial: Value = serde_json::from_str(&d2).unwrap();
            assert_eq!(dial["host"], "custom-local-box");
            assert_eq!(dial["service"], "transcript/local-agent");
            s2.write_all(b"{\"ok\":true}\n").unwrap();
            let ev = TranscriptStreamFrame::Event(
                json!({
                    "id": "e-local",
                    "at": 0,
                    "seq": 0,
                    "kind": "say",
                    "say": { "text": "hello local" }
                })
                .as_object()
                .unwrap()
                .clone(),
            );
            let mut out = serde_json::to_vec(&ev).unwrap();
            out.push(b'\n');
            s2.write_all(&out).unwrap();
            let _ = hold_rx.recv();
        });

        sig.wait_until("live local entry", || {
            follower
                .with_fold(|st, _, f| *st == TranscriptFollowState::Live && f.entries.len() == 1)
        });

        follower.stop();
        let _ = hold_tx.send(());
        stream_srv.join().unwrap();
        ctrl_srv.join().unwrap();
    }

    #[test]
    fn dial_timeout_and_too_many_surface_error_instead_of_parking() {
        for code in ["timeout", "too_many"] {
            let dir = ScratchDir::new(&format!("dial-{code}"));
            let stream_path = dir.0.join("stream.sock");
            let listener = bind_sock(&stream_path);
            let code_owned = code.to_owned();
            let srv = thread::spawn(move || {
                let (mut s, _) = listener.accept().unwrap();
                let mut r = BufReader::new(s.try_clone().unwrap());
                let mut d = String::new();
                let mut st = String::new();
                r.read_line(&mut d).unwrap();
                r.read_line(&mut st).unwrap();
                let reply = format!(
                    "{{\"ok\":false,\"code\":\"{code_owned}\",\"message\":\"rejected\"}}\n"
                );
                s.write_all(reply.as_bytes()).unwrap();
            });

            let (sig, wake) = WakeSignal::new();
            let follower = TranscriptFollower::start(
                stream_path,
                None,
                TranscriptTarget::Agent {
                    name: "a".to_owned(),
                    host: Some("peer".to_owned()),
                },
                wake,
            );
            sig.wait_until(&format!("error on {code}"), || {
                matches!(follower.status().0, TranscriptFollowState::Error(ref m) if m.contains(code))
            });
            follower.stop();
            srv.join().unwrap();
        }
    }

    #[test]
    fn second_zero_progress_eof_surfaces_error_instead_of_parking() {
        let dir = ScratchDir::new("double-eof");
        let stream_path = dir.0.join("stream.sock");
        let listener = bind_sock(&stream_path);
        let srv = thread::spawn(move || {
            for _ in 0..2 {
                let (mut s, _) = listener.accept().unwrap();
                let mut r = BufReader::new(s.try_clone().unwrap());
                let mut d = String::new();
                let mut st = String::new();
                r.read_line(&mut d).unwrap();
                r.read_line(&mut st).unwrap();
                s.write_all(b"{\"ok\":true}\n").unwrap();
                drop(s);
            }
        });

        let (sig, wake) = WakeSignal::new();
        let follower = TranscriptFollower::start(
            stream_path,
            None,
            TranscriptTarget::Agent {
                name: "local-a".to_owned(),
                host: None,
            },
            wake,
        );
        sig.wait_until("error after second zero-progress EOF", || {
            matches!(follower.status().0, TranscriptFollowState::Error(_))
        });
        follower.stop();
        srv.join().unwrap();
    }

    #[test]
    fn remote_zero_progress_eof_with_up_watch_links_snapshot_bounds_redials_and_errors() {
        let dir = ScratchDir::new("remote-eof-up-snapshot");
        let stream_path = dir.0.join("stream.sock");
        let listener = bind_sock(&stream_path);
        let dials = Arc::new(std::sync::atomic::AtomicU64::new(0));
        let watches = Arc::new(std::sync::atomic::AtomicU64::new(0));
        let srv_dials = Arc::clone(&dials);
        let srv_watches = Arc::clone(&watches);
        let stop_srv = Arc::new(AtomicBool::new(false));
        let srv_stop = Arc::clone(&stop_srv);
        let wake_sock_path = stream_path.clone();

        let srv = thread::spawn(move || {
            while !srv_stop.load(Ordering::SeqCst) {
                let Ok((mut s, _)) = listener.accept() else {
                    break;
                };
                if srv_stop.load(Ordering::SeqCst) {
                    break;
                }
                let mut r = BufReader::new(s.try_clone().unwrap());
                let mut first = String::new();
                if r.read_line(&mut first).unwrap_or(0) == 0 {
                    continue;
                }
                let req: Value = serde_json::from_str(&first).unwrap_or(Value::Null);
                match req.get("op").and_then(Value::as_str) {
                    Some("watch_links") => {
                        srv_watches.fetch_add(1, Ordering::SeqCst);
                        // Immediately snapshot the remote link as already UP.
                        let _ = s.write_all(b"{\"ev\":\"link\",\"host\":\"peer2\",\"up\":true}\n");
                    }
                    Some("dial") => {
                        let n = srv_dials.fetch_add(1, Ordering::SeqCst) + 1;
                        let mut st = String::new();
                        let _ = r.read_line(&mut st);
                        let _ = s.write_all(b"{\"ok\":true}\n");
                        drop(s);
                        if n >= 10 {
                            // Safety ceiling so a regression fails fast instead of hanging.
                            break;
                        }
                    }
                    _ => {}
                }
            }
        });

        let (sig, wake) = WakeSignal::new();
        let follower = TranscriptFollower::start(
            stream_path,
            None,
            TranscriptTarget::Agent {
                name: "remote-a".to_owned(),
                host: Some("peer2".to_owned()),
            },
            wake,
        );
        sig.wait_until("bounded remote zero-progress EOF reaches Error", || {
            matches!(follower.status().0, TranscriptFollowState::Error(_))
        });
        follower.stop();
        stop_srv.store(true, Ordering::SeqCst);
        let _ = UnixStream::connect(&wake_sock_path);
        srv.join().unwrap();

        assert!(
            dials.load(Ordering::SeqCst) <= 3,
            "remote zero-progress EOF must cap dials at <= 3, got {}",
            dials.load(Ordering::SeqCst)
        );
        assert!(
            watches.load(Ordering::SeqCst) <= 1,
            "remote zero-progress EOF must not spin watch_links, got {}",
            watches.load(Ordering::SeqCst)
        );
    }
}
