//! Persistent client for the local bus's `<bus_dir>/control.sock` (`rmuxai` `agent bus run`).
//!
//! One persistent Unix-socket connection carries every fleet read, action, event and focus
//! update as newline-delimited JSON ([`agent_wire::ControlRequest`] out;
//! [`agent_wire::ControlResponse`], [`agent_wire::ControlEvent`] and
//! [`agent_wire::ControlClosingEvent`] in). The bus owns every fact; this client only carries
//! them.
//!
//! Liveness is event-driven with zero timers and zero polling:
//! - one reader thread (`fleet-control-sock`) blocks in `read(2)` while connected;
//! - on EOF it reports [`ControlNote::Down`], answers every pending request with an error so no
//!   caller waits forever, and blocks in a kernel [`SocketWatcher`] (`inotify`/`kqueue`) on the
//!   socket's directory until the socket is created, replaced or `chmod`ed again. The bus
//!   `chmod`s `control.sock` after `bind`+`listen`, so a refused connect simply waits for that
//!   event; there is no retry timer.
//! - after every (re)connect it sends `hello`, then replays the wanted state the bus dropped
//!   with the old connection: the `events_subscribe` filter and this client's focus (which the
//!   bus clears on EOF by design, so a quitting client needs no clear);
//! - a write that fails (a dead or wedged bus) ends the connection the same way, so nothing
//!   waits on a connection no one reads; requests made meanwhile wait for the redial.
//!
//! A connection that closes before its `hello` was answered (for example the bus's
//! `too_many_connections` refusal) is not redialed at once: the thread waits for the next
//! socket event, so a refusing bus can't spin it.

use std::collections::HashMap;
use std::ffi::OsStr;
use std::io::{self, BufRead, BufReader, Read as _, Write as _};
use std::net::Shutdown;
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};
use std::thread::{self, JoinHandle};
use std::time::Duration;

use agent_wire::{
    parse_control_line_bytes, ControlClosingEvent, ControlEvent, ControlHelloData, ControlLine,
    ControlOp, ControlRequest, ControlResponse,
};
use local_sock::{check_socket_parent, current_uid, verify_peer_uid};
use term_session::fs_watch::{SocketWatcher, WatchEvent, WatchWake};

/// Socket file name inside the bus directory.
pub const CONTROL_SOCKET_FILE: &str = "control.sock";

/// Largest reply line accepted from `control.sock` (the server's own cap, 16 MiB, plus slack
/// for the newline).
const MAX_LINE: u64 = 16 * 1024 * 1024 + 1;

/// Ceiling on one blocking request write. Requests are small and the bus always reads them; this
/// only bounds a write into a wedged bus. It is a syscall bound, never a wake-up.
pub(crate) const WRITE_TIMEOUT: Duration = Duration::from_secs(5);

/// The `hello` capability of a bus that can end a subscription without ending the connection.
const CAP_EVENTS_UNSUBSCRIBE: &str = "events_unsubscribe";

/// Default client name sent in `hello` when callers use [`ControlClient::start`].
pub const CLIENT_NAME: &str = "wall";

/// One `focus_set` record as `control.sock` accepts it. Empty strings are omitted on the wire.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct FocusRecord {
    /// The host the focused thing is on; empty for this host.
    pub target_host: String,
    /// The termd namespace; empty lets the bus pick (an agent's own).
    pub ns: String,
    /// The bare termd terminal id; empty for an agent (the bus fills it in).
    pub terminal: String,
    /// The agent, by its name on `target_host`.
    pub agent: Option<String>,
    /// The bot this focus is meant for.
    pub for_bot: Option<String>,
}

impl FocusRecord {
    /// A short human form for reports: `helper@laptop-2 for voicebot`,
    /// `terminal clock-1 in rs-wall on peer-a`.
    #[must_use]
    pub fn describe(&self) -> String {
        let mut out = match &self.agent {
            Some(a) => a.clone(),
            None => format!("terminal {} in {}", self.terminal, self.ns),
        };
        if !self.target_host.is_empty() {
            out.push_str(if self.agent.is_some() { "@" } else { " on " });
            out.push_str(&self.target_host);
        }
        if let Some(b) = &self.for_bot {
            out.push_str(" for ");
            out.push_str(b);
        }
        out
    }
}

/// `<agent dir>/.rmuxai/bus/control.sock` for `agent_program` (or `~/.local/bin/agent`).
#[must_use]
pub fn default_control_socket_path(agent_program: Option<&Path>) -> Option<PathBuf> {
    if let Some(dir) = agent_program
        .and_then(Path::parent)
        .filter(|p| !p.as_os_str().is_empty())
    {
        return Some(dir.join(".rmuxai/bus").join(CONTROL_SOCKET_FILE));
    }
    let home = std::env::var_os("HOME").filter(|h| !h.is_empty())?;
    Some(
        PathBuf::from(home)
            .join(".local/bin/.rmuxai/bus")
            .join(CONTROL_SOCKET_FILE),
    )
}

/// The usual `control.sock` for `agent_program`: `<agent dir>/.rmuxai/bus/control.sock` beside
/// an absolute program, else `~/.local/bin/.rmuxai/bus/control.sock`.
#[must_use]
pub fn control_socket_for(agent_program: &Path) -> Option<PathBuf> {
    default_control_socket_path(Some(agent_program).filter(|p| p.is_absolute()))
}

/// `agent` on `PATH`, else `~/.local/bin/agent` if executable, else bare `agent`.
#[must_use]
pub fn find_agent_binary() -> PathBuf {
    let home = std::env::var_os("HOME")
        .filter(|v| !v.is_empty())
        .map(PathBuf::from);
    resolve_agent_binary(std::env::var_os("PATH").as_deref(), home.as_deref())
}

fn is_executable_file(path: &Path) -> bool {
    use std::os::unix::fs::PermissionsExt as _;
    std::fs::metadata(path).is_ok_and(|m| m.is_file() && m.permissions().mode() & 0o111 != 0)
}

/// Resolves the `agent` binary from an explicit `PATH` and `HOME` (exposed for unit tests).
#[must_use]
pub fn resolve_agent_binary(path_var: Option<&OsStr>, home: Option<&Path>) -> PathBuf {
    if let Some(paths) = path_var {
        for dir in std::env::split_paths(paths) {
            if dir.as_os_str().is_empty() {
                continue;
            }
            let candidate = dir.join("agent");
            if is_executable_file(&candidate) {
                return candidate;
            }
        }
    }
    if let Some(home) = home {
        let local_bin = home.join(".local/bin/agent");
        if is_executable_file(&local_bin) {
            return local_bin;
        }
    }
    PathBuf::from("agent")
}

/// What the client reports, in order, through its sink.
#[derive(Debug)]
pub enum ControlNote {
    /// Connected and `hello` answered: the bus's identity and `(bus_instance, host_ver)`.
    Up(ControlHelloData),
    /// Not connected: the socket is absent, refused, closed, or `hello` failed. Sent once per
    /// outage (repeated only when the reason changes).
    Down(String),
    /// The reply to a request sent with [`ControlClient::request`]. Requests in flight when the
    /// connection ends get `ok: false` replies here, before the `Down`.
    Reply(ControlResponse),
    /// A pushed bus event (after `events_subscribe`).
    Event(Box<ControlEvent>),
    /// The bus said why it is about to close this connection.
    Closing(ControlClosingEvent),
    /// A focus request was answered; read it with [`ControlClient::focus_outcome`].
    FocusAnswered,
}

/// Receives [`ControlNote`]s on the reader thread; must not block.
pub type ControlSink = Arc<dyn Fn(ControlNote) + Send + Sync>;

/// How the bus answered the last focus this client sent.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FocusOutcome {
    /// What was sent: `Some` a `focus_set`, `None` a `focus_clear`.
    pub sent: Option<FocusRecord>,
    /// `Err` with the bus's (or the socket's) reason when it failed.
    pub result: Result<(), String>,
}

/// Wanted connection state, replayed after every reconnect.
#[derive(Default)]
struct Wanted {
    /// `Some(hosts)` while subscribed (empty = every host).
    subscribe: Option<Vec<String>>,
    /// `Some` while this client wants to hold focus.
    focus: Option<FocusRecord>,
}

struct Conn {
    client_name: String,
    /// Write half while connected and `hello` was answered.
    writer: Option<UnixStream>,
    /// Ids of caller requests awaiting replies on the current connection.
    pending: Vec<u64>,
    /// The connection just ended after being up, and the client is dialing again at once.
    redialing: bool,
    /// Requests made while redialing, sent (in order) once `hello` is answered.
    queued: Vec<(u64, ControlOp)>,
    /// The hosts this connection is subscribed to (the bus has no unsubscribe yet, so it stays
    /// subscribed until the connection ends).
    subscribed: Option<Vec<String>>,
    /// A handle to shut this connection down when a write to it fails.
    kill: Option<UnixStream>,
    /// Ids of internal replays (subscribe, focus) whose replies the client keeps to itself.
    internal: HashMap<u64, &'static str>,
    next_id: u64,
    wanted: Wanted,
    /// The focus the bus holds for this client as far as this connection knows: what the last
    /// focus request sent (`None` = cleared, which is also the state on a new connection).
    focus_sent: Option<FocusRecord>,
    /// A focus request is in flight; the next goes out when it is answered (newest wins).
    focus_in_flight: bool,
    /// Send the wanted focus even if it equals `focus_sent` (a retry the caller asked for).
    focus_force: bool,
    /// What the window thread reads without locking `Conn` (which a blocking write holds).
    board: Arc<Board>,
}

/// State the window thread reads: kept off the `Conn` mutex, which is held across blocking
/// socket writes (up to [`WRITE_TIMEOUT`] against a wedged bus).
#[derive(Default)]
struct Board {
    /// Connected and `hello` answered.
    up: AtomicBool,
    /// The last focus answer, and a counter bumped on each.
    focus: Mutex<(u64, Option<FocusOutcome>)>,
}

impl Conn {
    fn new(client_name: String, board: Arc<Board>) -> Self {
        Self {
            client_name,
            writer: None,
            pending: Vec::new(),
            redialing: false,
            queued: Vec::new(),
            subscribed: None,
            kill: None,
            internal: HashMap::new(),
            next_id: 1,
            wanted: Wanted::default(),
            focus_sent: None,
            focus_in_flight: false,
            focus_force: false,
            board,
        }
    }

    fn set_writer(&mut self, writer: Option<UnixStream>) {
        self.board.up.store(writer.is_some(), Ordering::SeqCst);
        self.writer = writer;
    }
}

struct Shared {
    socket_path: PathBuf,
    client_name: String,
    sink: ControlSink,
    conn: Mutex<Conn>,
    /// The same board `Conn` writes: read without `conn`.
    board: Arc<Board>,
    /// Full-duplex handle used only to shut the socket down from [`Drop`].
    shutdown: Mutex<Option<UnixStream>>,
    wake: Mutex<Option<WatchWake>>,
    stopped: AtomicBool,
    /// The last `hello` the bus answered (kept across outages: its paths are stable).
    hello: Mutex<Option<ControlHelloData>>,
    /// The reader thread's kernel tid, so tests can see it parked in the watcher's `poll`.
    #[cfg(all(test, target_os = "linux"))]
    tid: std::sync::atomic::AtomicU64,
}

impl Shared {
    fn conn(&self) -> MutexGuard<'_, Conn> {
        self.conn.lock().unwrap_or_else(|e| e.into_inner())
    }
}

/// The persistent `control.sock` client. Dropping it closes the connection (the bus clears this
/// client's focus on that EOF) and joins the reader thread.
pub struct ControlClient {
    shared: Arc<Shared>,
    thread: Option<JoinHandle<()>>,
}

impl ControlClient {
    /// Starts the reader thread for `socket_path` with the default client name ([`CLIENT_NAME`]),
    /// reporting through `sink`.
    pub fn start(socket_path: PathBuf, sink: ControlSink) -> io::Result<Self> {
        Self::start_with_client_name(socket_path, CLIENT_NAME, sink)
    }

    /// Starts the reader thread for `socket_path` sending `client_name` in `hello` and focus ops,
    /// reporting through `sink`.
    pub fn start_with_client_name(
        socket_path: PathBuf,
        client_name: impl Into<String>,
        sink: ControlSink,
    ) -> io::Result<Self> {
        let client_name = client_name.into();
        let (watcher, wake) = SocketWatcher::new(socket_path.clone(), None)?;
        let board = Arc::new(Board::default());
        let shared = Arc::new(Shared {
            socket_path,
            client_name: client_name.clone(),
            sink,
            conn: Mutex::new(Conn::new(client_name, Arc::clone(&board))),
            board,
            shutdown: Mutex::new(None),
            wake: Mutex::new(Some(wake)),
            stopped: AtomicBool::new(false),
            hello: Mutex::new(None),
            #[cfg(all(test, target_os = "linux"))]
            tid: std::sync::atomic::AtomicU64::new(0),
        });
        let t_shared = Arc::clone(&shared);
        let thread = thread::Builder::new()
            .name("fleet-control-sock".into())
            .spawn(move || run(&t_shared, watcher))?;
        Ok(Self {
            shared,
            thread: Some(thread),
        })
    }

    /// The socket this client dials.
    #[must_use]
    pub fn socket_path(&self) -> &Path {
        &self.shared.socket_path
    }

    /// Sends `op`, returning its request id; the answer arrives as [`ControlNote::Reply`] with
    /// that id. While the client is redialing right after a connection ended (a bus restart, or
    /// its own `unsubscribe`), the request waits for the new connection and is answered with an
    /// error if that dial fails. Fails at once while the bus is down.
    pub fn request(&self, op: ControlOp) -> Result<u64, String> {
        if self.shared.stopped.load(Ordering::SeqCst) {
            return Err("the control.sock client is closed".to_string());
        }
        let mut conn = self.shared.conn();
        let id = conn.next_id;
        if let Some(w) = conn.writer.as_mut() {
            if write_line(w, &ControlRequest { id, op: op.clone() }).is_ok() {
                conn.next_id += 1;
                conn.pending.push(id);
                return Ok(id);
            }
            // The connection is dead (or wedged) and the reader hasn't seen it yet: end it, so
            // the reader fails what was in flight and redials, and hold this for the redial.
            drop_connection(&mut conn);
        }
        if !conn.redialing {
            return Err("the local bus (control.sock) is not connected".to_string());
        }
        conn.next_id += 1;
        conn.queued.push((id, op));
        conn.pending.push(id);
        Ok(id)
    }

    /// Wants events for `hosts` (empty = every host) on this and every later connection.
    /// Returns `true` if a subscription was sent now, which the bus answers with a `connected`
    /// event; `false` if this connection already has it (or is down: the next connection
    /// subscribes, and its `connected` follows then).
    pub fn subscribe(&self, hosts: Vec<String>) -> bool {
        let mut conn = self.shared.conn();
        conn.wanted.subscribe = Some(hosts.clone());
        if conn.subscribed.as_ref() == Some(&hosts) || conn.writer.is_none() {
            return false;
        }
        send_internal(
            &mut conn,
            ControlOp::EventsSubscribe {
                hosts: hosts.clone(),
            },
            "events_subscribe",
        );
        if conn.writer.is_some() {
            conn.subscribed = Some(hosts);
            return true;
        }
        false
    }

    /// Stops wanting events, on this connection (`events_unsubscribe`, which keeps the
    /// connection, what is in flight on it, and this client's focus) and on later ones. A bus
    /// that doesn't offer `events_unsubscribe` in its `hello` keeps this connection subscribed
    /// (ending the connection would fail what is in flight and blink the focus); the caller
    /// ignores the events it doesn't want.
    pub fn unsubscribe(&self) {
        let offers = self
            .hello()
            .is_some_and(|h| h.capabilities.iter().any(|c| c == CAP_EVENTS_UNSUBSCRIBE));
        let mut conn = self.shared.conn();
        conn.wanted.subscribe = None;
        if offers && conn.subscribed.is_some() && conn.writer.is_some() {
            send_internal(
                &mut conn,
                ControlOp::EventsUnsubscribe,
                "events_unsubscribe",
            );
            if conn.writer.is_some() {
                conn.subscribed = None;
            }
        }
    }

    /// Wants (`Some`) or gives up (`None`) this client's focus, now and on every later
    /// connection. At most one focus request is in flight: a burst of changes (a lasso sweeping
    /// across terminals) sends the first and then only the newest, with no timer. Answers are
    /// reported through [`Self::focus_outcome`] and a [`ControlNote::FocusAnswered`].
    pub fn set_focus(&self, focus: Option<FocusRecord>) {
        let mut conn = self.shared.conn();
        conn.wanted.focus = focus;
        pump_focus(&mut conn);
    }

    /// Sends the wanted focus again on the next [`Self::set_focus`], even if unchanged: a retry
    /// after the bus refused it.
    pub fn resend_focus(&self) {
        self.shared.conn().focus_force = true;
    }

    /// The last focus answer and its counter (`0` before any).
    #[must_use]
    pub fn focus_outcome(&self) -> (u64, Option<FocusOutcome>) {
        self.shared
            .board
            .focus
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }

    /// Runs `f` while holding the connection lock, as a blocked write does.
    #[cfg(test)]
    pub(crate) fn with_conn_held<R>(&self, f: impl FnOnce() -> R) -> R {
        let _held = self.shared.conn();
        f()
    }

    /// The reader thread's kernel tid (`0` until it has started).
    #[cfg(all(test, target_os = "linux"))]
    pub(crate) fn reader_tid(&self) -> u64 {
        self.shared.tid.load(Ordering::Acquire)
    }

    /// The last `hello` the bus answered, if it ever did.
    #[must_use]
    pub fn hello(&self) -> Option<ControlHelloData> {
        self.shared
            .hello
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }

    /// Whether the client is connected and `hello` was answered.
    #[must_use]
    pub fn is_up(&self) -> bool {
        self.shared.board.up.load(Ordering::SeqCst)
    }

    /// Ends the connection for good, at once: a write blocked on a wedged bus fails now, and
    /// every later call is a no-op or an error. [`Drop`] then only joins the reader thread.
    pub fn close(&self) {
        self.shared.stopped.store(true, Ordering::SeqCst);
        self.reconnect();
    }

    /// Drops the current connection (if any) and dials again.
    fn reconnect(&self) {
        if let Some(s) = self
            .shared
            .shutdown
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .as_ref()
        {
            let _ = s.shutdown(Shutdown::Both);
        }
    }
}

impl Drop for ControlClient {
    fn drop(&mut self) {
        self.shared.stopped.store(true, Ordering::SeqCst);
        self.reconnect();
        // Dropping the only wake handle closes the self-pipe: a watcher wait returns `Closed`.
        self.shared
            .wake
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .take();
        if let Some(t) = self.thread.take() {
            if t.thread().id() != thread::current().id() {
                let _ = t.join();
            }
        }
    }
}

fn focus_op(client_name: &str, f: Option<FocusRecord>) -> ControlOp {
    match f {
        Some(f) => ControlOp::FocusSet {
            client: client_name.to_string(),
            target_host: f.target_host,
            ns: f.ns,
            terminal: f.terminal,
            session: String::new(),
            agent: f.agent,
            for_bot: f.for_bot,
        },
        None => ControlOp::FocusClear {
            client: client_name.to_string(),
        },
    }
}

/// Sends the wanted focus if it differs from what the bus holds and nothing is in flight.
fn pump_focus(conn: &mut Conn) {
    if conn.writer.is_none()
        || conn.focus_in_flight
        || (conn.wanted.focus == conn.focus_sent && !conn.focus_force)
    {
        return;
    }
    conn.focus_force = false;
    let want = conn.wanted.focus.clone();
    let op = focus_op(&conn.client_name, want.clone());
    match send_locked(conn, op) {
        Ok(id) => {
            conn.internal.insert(id, INTERNAL_FOCUS);
            conn.focus_in_flight = true;
            conn.focus_sent = want;
        }
        Err(e) => record_focus(conn, want, Err(e)),
    }
}

fn record_focus(conn: &mut Conn, sent: Option<FocusRecord>, result: Result<(), String>) {
    let mut focus = conn.board.focus.lock().unwrap_or_else(|e| e.into_inner());
    focus.0 += 1;
    focus.1 = Some(FocusOutcome { sent, result });
}

const INTERNAL_FOCUS: &str = "focus";

fn write_line(writer: &mut UnixStream, req: &ControlRequest) -> Result<(), String> {
    let mut line = serde_json::to_vec(req).map_err(|e| format!("encoding request: {e}"))?;
    line.push(b'\n');
    writer
        .write_all(&line)
        .map_err(|e| format!("writing to control.sock: {e}"))
}

fn send_locked(conn: &mut Conn, op: ControlOp) -> Result<u64, String> {
    let id = conn.next_id;
    let Some(writer) = conn.writer.as_mut() else {
        return Err("the local bus (control.sock) is not connected".to_string());
    };
    if let Err(e) = write_line(writer, &ControlRequest { id, op }) {
        drop_connection(conn);
        return Err(e);
    }
    conn.next_id += 1;
    Ok(id)
}

/// Ends the current connection after a failed write (a dead or wedged bus): the reader then
/// fails what was in flight and redials; new requests wait for the redial.
fn drop_connection(conn: &mut Conn) {
    conn.set_writer(None);
    conn.redialing = true;
    if let Some(k) = conn.kill.take() {
        let _ = k.shutdown(Shutdown::Both);
    }
}

/// Sends a replayable op now if connected; when not, the next connection replays it.
fn send_internal(conn: &mut Conn, op: ControlOp, what: &'static str) {
    if conn.writer.is_none() {
        return;
    }
    match send_locked(conn, op) {
        Ok(id) => {
            conn.internal.insert(id, what);
        }
        Err(e) => log::warn!("control.sock {what}: {e}"),
    }
}

/// Why a connection ended.
struct Ended {
    reason: String,
    /// `hello` was answered on it (so one immediate redial is reasonable).
    was_up: bool,
}

fn run(shared: &Shared, mut watcher: SocketWatcher) {
    #[cfg(all(test, target_os = "linux"))]
    if let Some(tid) = std::fs::read_to_string("/proc/thread-self/stat")
        .ok()
        .and_then(|s| s.split_whitespace().next()?.parse::<u64>().ok())
    {
        shared.tid.store(tid, Ordering::Release);
    }
    let mut last_down: Option<String> = None;
    loop {
        if shared.stopped.load(Ordering::SeqCst) {
            return;
        }
        // Arm before dialing so a bind (or the post-listen chmod) during the dial stays queued.
        watcher.arm();
        let ended = match dial(&shared.socket_path) {
            Ok(sock) => serve(shared, sock),
            Err(reason) => Ended {
                reason,
                was_up: false,
            },
        };
        if shared.stopped.load(Ordering::SeqCst) {
            return;
        }
        if !ended.was_up {
            // Requests held for this dial won't be sent: answer them before `Down`.
            fail_queued(shared, &ended.reason);
        }
        if last_down.as_deref() != Some(ended.reason.as_str()) {
            (shared.sink)(ControlNote::Down(ended.reason.clone()));
            last_down = Some(ended.reason);
        }
        if ended.was_up {
            // The connection had been up: one immediate redial (the bus may already be back),
            // holding new requests for it. If that dial fails, the next pass waits for the
            // socket.
            last_down = None;
            continue;
        }
        match watcher.wait() {
            WatchEvent::Closed => return,
            WatchEvent::Changed | WatchEvent::Woken => {}
        }
    }
}

/// Answers every request held for a redial that failed, and stops holding new ones.
fn fail_queued(shared: &Shared, reason: &str) {
    let ids: Vec<u64> = {
        let mut conn = shared.conn();
        conn.redialing = false;
        let ids: Vec<u64> = conn.queued.drain(..).map(|(id, _)| id).collect();
        conn.pending.retain(|id| !ids.contains(id));
        ids
    };
    for id in ids {
        (shared.sink)(ControlNote::Reply(ControlResponse {
            id,
            ok: false,
            error: format!("{reason} before replying"),
            ..ControlResponse::default()
        }));
    }
}

fn dial(path: &Path) -> Result<UnixStream, String> {
    let uid = current_uid();
    check_socket_parent(path, uid).map_err(|e| format!("{}: {e}", path.display()))?;
    let sock = UnixStream::connect(path).map_err(|e| format!("{}: {e}", path.display()))?;
    if let Err(e) = verify_peer_uid(&sock, uid) {
        let _ = sock.shutdown(Shutdown::Both);
        return Err(format!("{}: {e}", path.display()));
    }
    Ok(sock)
}

/// Runs one connection: `hello`, replay, then read until EOF. Returns why it ended.
fn serve(shared: &Shared, sock: UnixStream) -> Ended {
    // A dial that fails before `hello` closes its socket now, not when the next dial replaces it.
    let fail = |reason: String| {
        shared
            .shutdown
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .take();
        Ended {
            reason,
            was_up: false,
        }
    };
    let (mut writer, reader) = match (sock.try_clone(), sock.try_clone()) {
        (Ok(w), Ok(r)) => (w, r),
        (Err(e), _) | (_, Err(e)) => return fail(format!("control.sock: {e}")),
    };
    let _ = writer.set_write_timeout(Some(WRITE_TIMEOUT));
    *shared.shutdown.lock().unwrap_or_else(|e| e.into_inner()) = Some(sock);
    if shared.stopped.load(Ordering::SeqCst) {
        return fail("stopped".into());
    }
    let mut reader = BufReader::new(reader);

    // `hello` is answered before anything else is sent, so its reply is the first `id` line.
    let hello = ControlRequest {
        id: 0,
        op: ControlOp::Hello {
            client: shared.client_name.clone(),
        },
    };
    if let Err(e) = write_line(&mut writer, &hello) {
        return fail(e);
    }
    let hello_data = loop {
        match read_line(&mut reader) {
            Ok(Some(line)) => match parse_control_line_bytes(&line) {
                ControlLine::Reply(r) if r.id == 0 => {
                    if !r.ok {
                        return fail(format!("control.sock hello: {}", r.error));
                    }
                    match r
                        .data
                        .as_deref()
                        .map(|d| serde_json::from_str::<ControlHelloData>(d.get()))
                    {
                        Some(Ok(h)) => break h,
                        Some(Err(e)) => return fail(format!("control.sock hello reply: {e}")),
                        None => return fail("control.sock hello reply has no data".into()),
                    }
                }
                ControlLine::Closing(c) => {
                    return fail(format!("control.sock closing: {} {}", c.reason, c.message))
                }
                _ => {}
            },
            Ok(None) => return fail("control.sock closed before hello".into()),
            Err(e) => return fail(e),
        }
    };

    // Up: publish the writer and replay wanted state under one lock, so a concurrent
    // `subscribe`/`set_focus` either lands before (and is replayed) or after (and is sent).
    {
        let mut conn = shared.conn();
        conn.set_writer(Some(writer));
        conn.redialing = false;
        conn.subscribed = None;
        conn.kill = shared
            .shutdown
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .as_ref()
            .and_then(|s| s.try_clone().ok());
        // Requests held for this connection go first, in order; nothing else was pending.
        let queued = std::mem::take(&mut conn.queued);
        conn.pending
            .retain(|id| queued.iter().any(|(q, _)| q == id));
        conn.internal.clear();
        // A failed write ends the connection (its reader sees EOF and fails everything still
        // pending, these included) rather than writing on after a partial line.
        for (id, op) in queued {
            let Some(w) = conn.writer.as_mut() else { break };
            if let Err(e) = write_line(w, &ControlRequest { id, op }) {
                log::warn!("control.sock: a held request: {e}");
                drop_connection(&mut conn);
            }
        }
        // A new connection holds no focus for this client (the bus cleared it on the old one's
        // EOF, or is new).
        conn.focus_sent = None;
        conn.focus_in_flight = false;
        if let Some(hosts) = conn.wanted.subscribe.clone() {
            send_internal(
                &mut conn,
                ControlOp::EventsSubscribe {
                    hosts: hosts.clone(),
                },
                "events_subscribe",
            );
            if conn.writer.is_some() {
                conn.subscribed = Some(hosts);
            }
        }
        pump_focus(&mut conn);
    }
    *shared.hello.lock().unwrap_or_else(|e| e.into_inner()) = Some(hello_data.clone());
    (shared.sink)(ControlNote::Up(hello_data));

    let reason = loop {
        match read_line(&mut reader) {
            Ok(Some(line)) => match parse_control_line_bytes(&line) {
                ControlLine::Reply(r) => {
                    let mut conn = shared.conn();
                    if let Some(what) = conn.internal.remove(&r.id) {
                        if what == INTERNAL_FOCUS {
                            conn.focus_in_flight = false;
                            let sent = conn.focus_sent.clone();
                            let result = if r.ok { Ok(()) } else { Err(r.error.clone()) };
                            record_focus(&mut conn, sent, result);
                            // A failed set is not retried until the want changes.
                            pump_focus(&mut conn);
                            drop(conn);
                            (shared.sink)(ControlNote::FocusAnswered);
                        } else if !r.ok {
                            drop(conn);
                            log::warn!("control.sock {what}: {}", r.error);
                        }
                        continue;
                    }
                    if let Some(i) = conn.pending.iter().position(|id| *id == r.id) {
                        conn.pending.swap_remove(i);
                        drop(conn);
                        (shared.sink)(ControlNote::Reply(r));
                    }
                }
                ControlLine::Event(e) => (shared.sink)(ControlNote::Event(e)),
                ControlLine::Closing(c) => (shared.sink)(ControlNote::Closing(c)),
                ControlLine::UnknownEvent(ev) => {
                    log::warn!("control.sock: skipping an event of unknown kind {ev:?}")
                }
                ControlLine::Other(why) => log::warn!("control.sock: skipping a line: {why}"),
            },
            Ok(None) => break "control.sock closed".to_string(),
            Err(e) => break e,
        }
    };

    // Down: fail every caller still waiting, then let `run` report `Down`. New requests are
    // held for the immediate redial.
    let pending = {
        let mut conn = shared.conn();
        conn.set_writer(None);
        conn.kill = None;
        conn.subscribed = None;
        conn.redialing = !shared.stopped.load(Ordering::SeqCst);
        conn.internal.clear();
        // Requests held for the redial stay pending; the rest were on this connection.
        let held: Vec<u64> = conn.queued.iter().map(|(id, _)| *id).collect();
        let (keep, lost): (Vec<u64>, Vec<u64>) =
            conn.pending.drain(..).partition(|id| held.contains(id));
        conn.pending = keep;
        lost
    };
    shared
        .shutdown
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .take();
    for id in pending {
        (shared.sink)(ControlNote::Reply(ControlResponse {
            id,
            ok: false,
            error: format!("{reason} before replying"),
            ..ControlResponse::default()
        }));
    }
    Ended {
        reason,
        was_up: true,
    }
}

/// Reads one NDJSON line (without its newline); `Ok(None)` on clean EOF.
fn read_line(reader: &mut BufReader<UnixStream>) -> Result<Option<Vec<u8>>, String> {
    let mut buf = Vec::new();
    loop {
        buf.clear();
        let n = reader
            .by_ref()
            .take(MAX_LINE)
            .read_until(b'\n', &mut buf)
            .map_err(|e| format!("reading control.sock: {e}"))?;
        if n == 0 {
            return Ok(None);
        }
        if buf.last() != Some(&b'\n') {
            if n as u64 >= MAX_LINE {
                return Err("control.sock sent a line over 16 MiB".to_string());
            }
            // EOF mid-line: the bus died while writing.
            return Ok(None);
        }
        buf.pop();
        if buf.iter().all(u8::is_ascii_whitespace) {
            continue;
        }
        return Ok(Some(buf));
    }
}
