//! An in-process stand-in for `agent bus run`'s `control.sock` and `stream.sock`, for tests of
//! this crate and of the wall's host (`test-support` feature). It speaks the real `agent-wire`
//! envelopes and records every request; tests drive it synchronously (no sleeps): set what the
//! bus would answer, push events, and wait on what the wall asked.
//!
//! What it serves:
//! - `hello`, `events_subscribe` (answered, then a `connected` event), `focus_set`/`focus_clear`;
//! - `rpc view` from [`FakeBus::set_view`] (hosts, `local`, `only` and `departed` applied as the
//!   bus applies them), `rpc transcript` from [`FakeBus::set_transcript`], and any other `rpc`
//!   from [`FakeBus::set_reply`] (default: `ok` with no data); transcripts and streams are keyed by
//!   session id without its harness qualifier (or by agent);
//! - `stream.sock` `transcript-session/<harness:id>` (and `transcript/<agent>`) dials, whose
//!   frames the test sends.

use std::collections::{HashMap, VecDeque};
use std::fs::OpenOptions;
use std::io::{BufRead as _, BufReader, Read as _, Seek as _, SeekFrom, Write as _};
use std::net::Shutdown;
use std::os::unix::fs::PermissionsExt as _;
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex, MutexGuard};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use agent_wire::{
    ControlEvent, ControlHelloData, ControlOp, ControlRequest, ControlResponse, KindedEvent,
    ManageView, Slice, TranscriptResponse, TranscriptSession, TranscriptStreamFrame,
    CONNECTED_START, CONTROL_EV_BUS,
};

/// How long a `wait_*` call waits before failing the test (never a sleep: it waits on a condvar).
pub const CEILING: Duration = Duration::from_secs(10);

static SEQ: AtomicUsize = AtomicUsize::new(0);

/// One `rpc` the wall sent.
#[derive(Clone, Debug)]
pub struct Recorded {
    pub target: String,
    pub rpc: String,
    pub payload: serde_json::Value,
}

/// What a transcript stream subscriber asked.
#[derive(Clone, Debug)]
pub struct StreamDial {
    pub host: String,
    pub service: String,
    pub start: serde_json::Value,
}

/// Configuration for running [`run_daemon`] as a standalone fake bus process
/// (replaces `tools/fake-bus.py` for external wall smoke scripts).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct DaemonOptions {
    pub bus_dir: PathBuf,
    pub host: Option<String>,
    pub view_path: Option<PathBuf>,
    pub events_path: Option<PathBuf>,
    pub transcript_tail: Option<PathBuf>,
    pub transcript_earlier: Option<PathBuf>,
    pub transcript_follow: Option<PathBuf>,
    pub down_flag: Option<PathBuf>,
    pub reject_focus_flag: Option<PathBuf>,
    pub hold_focus_flag: Option<PathBuf>,
    pub requests_log: Option<PathBuf>,
    pub focus_log: Option<PathBuf>,
    pub rpc_errors: HashMap<String, String>,
}

#[derive(Default)]
struct DaemonConfig {
    enabled: bool,
    ready_path: Option<PathBuf>,
    view_path: Option<PathBuf>,
    transcript_tail: Option<PathBuf>,
    transcript_earlier: Option<PathBuf>,
    transcript_follow: Option<PathBuf>,
    reject_focus_flag: Option<PathBuf>,
    hold_focus_flag: Option<PathBuf>,
    requests_log: Option<PathBuf>,
    focus_log: Option<PathBuf>,
    rpc_errors: HashMap<String, String>,
}

#[derive(Default)]
struct State {
    up: bool,
    local_host: String,
    stream_socket: String,
    bus_instance: String,
    host_ver: u64,
    view: ManageView,
    transcripts: HashMap<String, VecDeque<Result<TranscriptResponse, String>>>,
    replies: HashMap<String, VecDeque<Result<serde_json::Value, String>>>,
    requests: Vec<Recorded>,
    focus: Vec<ControlOp>,
    subscribers: Vec<(u64, Arc<Mutex<UnixStream>>, Vec<String>)>,
    conns: Vec<UnixStream>,
    hold: bool,
    held: Vec<(Arc<Mutex<UnixStream>>, Vec<u8>)>,
    dials: Vec<StreamDial>,
    streams: HashMap<String, Vec<UnixStream>>,
    next_conn: u64,
    hellos: usize,
    /// Accept `stream.sock` dials but never answer them.
    mute_dials: bool,
    /// Act as a bus from before `events_unsubscribe` (not offered, refused).
    no_unsubscribe: bool,
    no_practice: bool,
    /// Whether `hello` offers `roster` (off by default: most tests read agents alone).
    offers_roster: bool,
    practice_read_error: Option<String>,
    daemon: DaemonConfig,
}

struct Inner {
    state: Mutex<State>,
    changed: Condvar,
    stopped: AtomicBool,
    /// Called whenever the bus's state changes (a request, a dial, a subscription).
    observer: Mutex<Option<Arc<dyn Fn() + Send + Sync>>>,
}

impl Inner {
    fn notify(&self) {
        self.changed.notify_all();
        if let Some(f) = self
            .observer
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .as_ref()
        {
            f();
        }
    }
}

impl Inner {
    fn lock(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(|e| e.into_inner())
    }
}

/// A fake bus directory with a serving `control.sock` and `stream.sock`.
pub struct FakeBus {
    dir: PathBuf,
    inner: Arc<Inner>,
    threads: Vec<JoinHandle<()>>,
}

impl FakeBus {
    /// Starts serving as host `local_host` in a fresh private directory under `/tmp`.
    pub fn start(local_host: &str) -> Self {
        let dir = PathBuf::from(format!(
            "/tmp/wfb-{}-{}",
            std::process::id(),
            SEQ.fetch_add(1, Ordering::SeqCst)
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("fake bus dir");
        std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o700))
            .expect("fake bus dir mode");
        let inner = Arc::new(Inner {
            state: Mutex::new(State {
                local_host: local_host.to_string(),
                ..State::default()
            }),
            changed: Condvar::new(),
            stopped: AtomicBool::new(false),
            observer: Mutex::new(None),
        });
        let mut bus = Self {
            dir,
            inner,
            threads: Vec::new(),
        };
        bus.come_up();
        bus
    }

    /// Calls `f` whenever the bus's state changes, so a test can wait on the bus and the wall
    /// together.
    pub fn observe(&self, f: Arc<dyn Fn() + Send + Sync>) {
        *self
            .inner
            .observer
            .lock()
            .unwrap_or_else(|e| e.into_inner()) = Some(f);
    }

    /// `<dir>/control.sock`.
    pub fn control_path(&self) -> PathBuf {
        self.dir.join("control.sock")
    }

    /// `<dir>/stream.sock`.
    pub fn stream_path(&self) -> PathBuf {
        self.dir.join("stream.sock")
    }

    /// This fake bus's instance id (new on every [`Self::come_up`]).
    pub fn bus_instance(&self) -> String {
        self.inner.lock().bus_instance.clone()
    }

    /// Binds both sockets (as the bus does: bind, listen, then `chmod`) with a new instance id.
    pub fn come_up(&mut self) {
        self.try_come_up().expect("fake bus come_up");
    }

    /// Fallible version of [`Self::come_up`] used by [`run_daemon`] so bind/chmod/spawn errors
    /// return cleanly instead of panicking.
    fn try_come_up(&mut self) -> Result<(), String> {
        let ready_path = {
            let mut st = self.inner.lock();
            if st.up {
                return Ok(());
            }
            if st.daemon.enabled {
                std::fs::create_dir_all(&self.dir)
                    .map_err(|err| format!("failed to create {}: {err}", self.dir.display()))?;
                let _ = std::fs::set_permissions(&self.dir, std::fs::Permissions::from_mode(0o700));
            }
            st.up = true;
            st.host_ver = 1;
            st.stream_socket = self.dir.join("stream.sock").to_string_lossy().into_owned();
            st.bus_instance = format!("fake-{}", SEQ.fetch_add(1, Ordering::SeqCst));
            st.daemon.ready_path.clone()
        };
        for (path, stream) in [(self.control_path(), false), (self.stream_path(), true)] {
            let _ = std::fs::remove_file(&path);
            let listener = UnixListener::bind(&path).map_err(|e| {
                self.go_down();
                format!("bind {}: {e}", path.display())
            })?;
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600)).map_err(
                |e| {
                    self.go_down();
                    format!("chmod {}: {e}", path.display())
                },
            )?;
            let inner = Arc::clone(&self.inner);
            let path2 = path.clone();
            let handle = thread::Builder::new()
                .name("fake-bus-accept".into())
                .spawn(move || accept_loop(&inner, &listener, &path2, stream))
                .map_err(|e| {
                    self.go_down();
                    format!("spawn accept thread: {e}")
                })?;
            self.threads.push(handle);
        }
        if let Some(ready) = ready_path {
            std::fs::write(&ready, format!("{}\n", std::process::id())).map_err(|e| {
                self.go_down();
                format!("write {}: {e}", ready.display())
            })?;
        }
        self.inner.notify();
        Ok(())
    }

    /// The bus goes away: both sockets are unlinked and every connection closes.
    pub fn go_down(&mut self) {
        let (ready_path, conns) = {
            let mut st = self.inner.lock();
            if !st.up {
                return;
            }
            st.up = false;
            st.subscribers.clear();
            st.held.clear();
            let mut conns: Vec<UnixStream> = std::mem::take(&mut st.conns);
            for (_, s) in st.streams.drain() {
                conns.extend(s);
            }
            (st.daemon.ready_path.clone(), conns)
        };
        if let Some(ready) = ready_path {
            let _ = std::fs::remove_file(ready);
        }
        for path in [self.control_path(), self.stream_path()] {
            // Wake the accept loop (it sees `up == false` and exits), then unlink.
            let _ = UnixStream::connect(&path);
            let _ = std::fs::remove_file(&path);
        }
        for c in conns {
            let _ = c.shutdown(Shutdown::Both);
        }
        self.inner.notify();
        for t in self.threads.drain(..) {
            let _ = t.join();
        }
    }

    /// What `rpc view` answers (filtered per request).
    pub fn set_view(&self, view: ManageView) {
        self.inner.lock().view = view;
    }

    /// Edits the view `rpc view` answers.
    pub fn edit_view(&self, f: impl FnOnce(&mut ManageView)) {
        f(&mut self.inner.lock().view);
    }

    /// Queues `rpc transcript` answers for `agent`, in order (the last one repeats).
    pub fn set_transcript(&self, agent: &str, page: Result<TranscriptResponse, String>) {
        self.inner
            .lock()
            .transcripts
            .entry(agent.to_string())
            .or_default()
            .push_back(page);
    }

    /// Queues answers for `rpc` (any op but `view` and `transcript`), in order (the last one
    /// repeats).
    pub fn set_reply(&self, rpc: &str, reply: Result<serde_json::Value, String>) {
        self.inner
            .lock()
            .replies
            .entry(rpc.to_string())
            .or_default()
            .push_back(reply);
    }

    /// Holds every `rpc` reply until [`Self::release`] (to see the wall with reads in flight).
    pub fn hold_replies(&self, hold: bool) {
        self.inner.lock().hold = hold;
    }

    /// Sends every held reply, in order.
    pub fn release(&self) {
        let held = std::mem::take(&mut self.inner.lock().held);
        for (w, line) in held {
            let _ = w.lock().unwrap_or_else(|e| e.into_inner()).write_all(&line);
        }
    }

    /// Pushes a bus event to every subscriber whose hosts match, stamped with the next
    /// `host_ver`.
    pub fn push_event(&self, event: KindedEvent) {
        let (subs, line) = {
            let mut st = self.inner.lock();
            st.host_ver += 1;
            let ev = ControlEvent {
                ev: CONTROL_EV_BUS.to_string(),
                bus_instance: st.bus_instance.clone(),
                host_ver: st.host_ver,
                event: event.clone(),
            };
            let mut line = serde_json::to_vec(&ev).expect("event json");
            line.push(b'\n');
            let host = event_host(&event);
            let subs: Vec<_> = st
                .subscribers
                .iter()
                .filter(|(_, _, hosts)| {
                    hosts.is_empty() || host.is_empty() || hosts.contains(&host)
                })
                .map(|(_, w, _)| Arc::clone(w))
                .collect();
            (subs, line)
        };
        for w in subs {
            let _ = w.lock().unwrap_or_else(|e| e.into_inner()).write_all(&line);
        }
    }

    /// Every `rpc` the wall sent so far.
    pub fn requests(&self) -> Vec<Recorded> {
        self.inner.lock().requests.clone()
    }

    /// The `rpc`s named `rpc` the wall sent so far.
    pub fn requests_of(&self, rpc: &str) -> Vec<Recorded> {
        self.requests()
            .into_iter()
            .filter(|r| r.rpc == rpc)
            .collect()
    }

    /// Every `focus_set`/`focus_clear` the wall sent so far.
    pub fn focus_ops(&self) -> Vec<ControlOp> {
        self.inner.lock().focus.clone()
    }

    /// How many connections subscribed to events right now.
    pub fn subscriber_count(&self) -> usize {
        self.inner.lock().subscribers.len()
    }

    /// How many `hello`s were answered.
    pub fn hellos(&self) -> usize {
        self.inner.lock().hellos
    }

    /// Refuse every `view` read that names `practice` with `error` (`None`: serve them again).
    pub fn refuse_practice_reads(&self, error: Option<&str>) {
        self.inner.lock().practice_read_error = error.map(str::to_string);
    }

    /// Whether `hello` offers `roster` (on: a bus that starts agents for the wall). Takes
    /// effect at the next `hello`.
    pub fn offer_roster(&self, offer: bool) {
        self.inner.lock().offers_roster = offer;
    }

    /// Whether `hello` offers `practice` (off: a bus from before the practice view). Takes
    /// effect at the next `hello`.
    pub fn offer_practice(&self, offer: bool) {
        self.inner.lock().no_practice = !offer;
    }

    /// Acts as a bus from before `events_unsubscribe`: `hello` doesn't offer it and the op is
    /// refused.
    pub fn without_unsubscribe(&self) {
        self.inner.lock().no_unsubscribe = true;
    }

    /// Accepts later `stream.sock` dials without ever answering them (a slow or wedged bus).
    pub fn mute_dials(&self, mute: bool) {
        self.inner.lock().mute_dials = mute;
    }

    /// Every `stream.sock` dial so far.
    pub fn dials(&self) -> Vec<StreamDial> {
        self.inner.lock().dials.clone()
    }

    /// Sends `frame` on every open transcript stream for `agent` (a session id, or an agent).
    pub fn stream_send(&self, agent: &str, frame: &TranscriptStreamFrame) {
        let mut line = serde_json::to_vec(frame).expect("frame json");
        line.push(b'\n');
        let st = self.inner.lock();
        for s in st.streams.get(agent).into_iter().flatten() {
            let _ = (&*s).write_all(&line);
        }
    }

    /// Closes every open transcript stream for `agent` (a bare EOF).
    pub fn stream_close(&self, agent: &str) {
        let streams = self.inner.lock().streams.remove(agent).unwrap_or_default();
        for s in streams {
            let _ = s.shutdown(Shutdown::Both);
        }
    }

    /// Waits until `pred` holds for the requests so far; panics after [`CEILING`].
    pub fn wait_requests(&self, what: &str, pred: impl Fn(&[Recorded]) -> bool) -> Vec<Recorded> {
        self.wait(what, |st| pred(&st.requests).then(|| st.requests.clone()))
    }

    /// Waits until `n` subscribers are connected; panics after [`CEILING`].
    pub fn wait_subscribers(&self, n: usize) {
        self.wait(&format!("{n} subscriber(s)"), |st| {
            (st.subscribers.len() == n).then_some(())
        });
    }

    /// Waits until `n` `stream.sock` dials happened; panics after [`CEILING`].
    pub fn wait_dials(&self, n: usize) {
        self.wait(&format!("{n} stream dial(s)"), |st| {
            (st.dials.len() >= n).then_some(())
        });
    }

    /// Waits until a transcript stream for `agent` is open; panics after [`CEILING`].
    pub fn wait_stream(&self, agent: &str) {
        self.wait(&format!("a transcript/{agent} stream"), |st| {
            st.streams
                .get(agent)
                .is_some_and(|v| !v.is_empty())
                .then_some(())
        });
    }

    fn wait<T>(&self, what: &str, f: impl Fn(&State) -> Option<T>) -> T {
        let deadline = Instant::now() + CEILING;
        let mut st = self.inner.lock();
        loop {
            if let Some(v) = f(&st) {
                return v;
            }
            let left = deadline.saturating_duration_since(Instant::now());
            assert!(!left.is_zero(), "fake bus: timed out waiting for {what}");
            st = self
                .inner
                .changed
                .wait_timeout(st, left)
                .unwrap_or_else(|e| e.into_inner())
                .0;
        }
    }
}

impl Drop for FakeBus {
    fn drop(&mut self) {
        self.inner.stopped.store(true, Ordering::SeqCst);
        self.go_down();
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

fn event_host(ev: &KindedEvent) -> String {
    match ev {
        KindedEvent::Waiting { host, .. } | KindedEvent::Alive { host, .. } => host.clone(),
        KindedEvent::Status(e) => e.host.clone(),
        KindedEvent::Agent(e) => e.host.clone(),
        KindedEvent::Session(e) => e.host.clone(),
        KindedEvent::Changed(e) => e.host.clone(),
        KindedEvent::Message(m) => m.host().to_string(),
        KindedEvent::Focus(e) => e.host.clone(),
        KindedEvent::ClientFocus(e) => e.host.clone(),
        KindedEvent::Connected { .. } => String::new(),
    }
}

fn accept_loop(inner: &Arc<Inner>, listener: &UnixListener, path: &Path, stream: bool) {
    let _ = path;
    for conn in listener.incoming() {
        if inner.stopped.load(Ordering::SeqCst) || !inner.lock().up {
            return;
        }
        let Ok(conn) = conn else { continue };
        let inner2 = Arc::clone(inner);
        let _ = thread::Builder::new()
            .name("fake-bus-conn".into())
            .spawn(move || {
                if stream {
                    serve_stream(&inner2, conn);
                } else {
                    serve_control(&inner2, conn);
                }
            });
    }
}

fn serve_control(inner: &Arc<Inner>, conn: UnixStream) {
    let id = {
        let mut st = inner.lock();
        st.next_conn += 1;
        if let Ok(c) = conn.try_clone() {
            st.conns.push(c);
        }
        st.next_conn
    };
    let writer = Arc::new(Mutex::new(conn.try_clone().expect("fake bus clone")));
    let reader = BufReader::new(conn);
    let mut saw_hello = false;
    let mut client_name = String::new();
    for line in reader.lines() {
        let Ok(line) = line else { break };
        let Ok(req) = serde_json::from_str::<ControlRequest>(&line) else {
            continue;
        };
        if let ControlOp::Hello { ref client } = req.op {
            saw_hello = true;
            client_name.clone_from(client);
        }
        handle_request(inner, id, &writer, req);
        inner.notify();
    }
    let disconnect_log = {
        let mut st = inner.lock();
        st.subscribers.retain(|(c, _, _)| *c != id);
        let was_up = st.up && !inner.stopped.load(Ordering::SeqCst);
        if saw_hello && was_up {
            st.daemon.focus_log.clone()
        } else {
            None
        }
    };
    if let Some(path) = disconnect_log {
        append_jsonl(
            inner,
            Some(&path),
            &serde_json::json!({ "op": "disconnect", "client": client_name }),
        );
    }
    inner.notify();
}

fn reply_line(resp: &ControlResponse) -> Vec<u8> {
    let mut line = serde_json::to_vec(resp).expect("reply json");
    line.push(b'\n');
    line
}

fn send(writer: &Arc<Mutex<UnixStream>>, line: &[u8]) {
    let _ = writer
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .write_all(line);
}

fn append_jsonl(inner: &Inner, path: Option<&PathBuf>, val: &serde_json::Value) {
    let Some(path) = path else {
        return;
    };
    let Ok(mut line) = serde_json::to_vec(val) else {
        return;
    };
    line.push(b'\n');
    let _guard = inner.lock();
    if let Ok(mut fh) = OpenOptions::new().create(true).append(true).open(path) {
        let _ = fh.write_all(&line);
        let _ = fh.flush();
    }
}

fn read_view_with_retry(path: &Path) -> Result<ManageView, String> {
    for attempt in 0..5 {
        let text =
            std::fs::read_to_string(path).map_err(|e| format!("read {}: {e}", path.display()))?;
        match serde_json::from_str::<ManageView>(&text) {
            Ok(v) => return Ok(v),
            Err(e) if attempt < 4 => {
                let _ = e;
                thread::sleep(Duration::from_millis(10));
            }
            Err(e) => return Err(format!("parse {}: {e}", path.display())),
        }
    }
    unreachable!()
}

fn read_jsonl_values(path: &Path) -> Vec<serde_json::Value> {
    let Ok(text) = std::fs::read_to_string(path) else {
        return Vec::new();
    };
    text.lines()
        .map(str::trim)
        .filter(|l| !l.is_empty())
        .filter_map(|l| serde_json::from_str::<serde_json::Value>(l).ok())
        .collect()
}

fn read_view_fixture(path: Option<&PathBuf>, local_host: &str) -> ManageView {
    if let Some(p) = path.filter(|p| p.exists()) {
        match read_view_with_retry(p) {
            Ok(mut view) => {
                if view.host.is_empty() {
                    view.host = local_host.to_string();
                }
                return view;
            }
            Err(err) => {
                eprintln!("fake-bus: failed to read view fixture: {err}");
            }
        }
    }
    ManageView {
        at: "2026-12-04T00:00:00Z".into(),
        host: local_host.to_string(),
        hosts: vec![agent_wire::HostView {
            host: local_host.to_string(),
            reachable: true,
            ..Default::default()
        }],
        ..Default::default()
    }
}

fn parse_transcript_fixture(
    path: &Path,
    fallback_session_path: Option<&PathBuf>,
    view_doc: &ManageView,
    agent: &str,
) -> TranscriptResponse {
    let mut session_map: Option<serde_json::Map<String, serde_json::Value>> = None;
    let mut events = Vec::new();

    for obj in read_jsonl_values(path) {
        let Some(mut map) = obj.as_object().cloned() else {
            continue;
        };
        let ty = map
            .remove("type")
            .and_then(|v| v.as_str().map(str::to_string));
        if ty.as_deref() == Some("session") {
            map.remove("cwd");
            map.remove("path");
            session_map = Some(map);
        } else {
            events.push(serde_json::Value::Object(map));
        }
    }

    if session_map.is_none() {
        if let Some(fallback) = fallback_session_path {
            for obj in read_jsonl_values(fallback) {
                let Some(mut map) = obj.as_object().cloned() else {
                    continue;
                };
                if map.get("type").and_then(|v| v.as_str()) == Some("session") {
                    map.remove("type");
                    map.remove("cwd");
                    map.remove("path");
                    session_map = Some(map);
                    break;
                }
            }
        }
    }

    let mut session: TranscriptSession = session_map
        .map(|m| serde_json::from_value(serde_json::Value::Object(m)).unwrap_or_default())
        .unwrap_or_default();

    if session.size <= 0 {
        let unqualified_agent = unqualified(agent);
        'outer: for hv in &view_doc.hosts {
            for s in &hv.sessions {
                let matches_agent = !agent.is_empty() && s.agent == agent;
                let matches_sid = (!session.session_id.is_empty()
                    && s.session_id == session.session_id)
                    || (!unqualified_agent.is_empty() && s.session_id == unqualified_agent);
                if matches_agent || matches_sid {
                    session.size = s.size;
                    if session.session_id.is_empty() && !s.session_id.is_empty() {
                        session.session_id.clone_from(&s.session_id);
                    }
                    if session.harness.is_empty() && !s.harness.is_empty() {
                        session.harness.clone_from(&s.harness);
                    }
                    break 'outer;
                }
            }
        }
    }
    if session.size <= 0 {
        session.size = 4096;
    }
    if !agent.is_empty() && session.agent_name.is_empty() {
        session.agent_name = agent.to_string();
    }

    let first_at = events
        .iter()
        .filter_map(|e| e.get("at").and_then(serde_json::Value::as_i64))
        .min()
        .unwrap_or(-1);

    let last = events
        .iter()
        .filter_map(|e| {
            let at = e.get("at").and_then(serde_json::Value::as_i64)?;
            let provisional = e
                .get("say")
                .and_then(|s| s.get("provisional"))
                .and_then(serde_json::Value::as_bool)
                == Some(true);
            if provisional {
                return None;
            }
            let seq = e
                .get("seq")
                .and_then(serde_json::Value::as_i64)
                .unwrap_or(-1);
            Some((at, seq))
        })
        .max_by_key(|&(at, seq)| (at, seq));

    let (next_from, next_seq) = match last {
        Some((at, seq)) => (at, seq),
        None => (-1, -1),
    };

    TranscriptResponse {
        agent: agent.to_string(),
        size: session.size,
        session,
        events,
        from: -1,
        first_at,
        has_earlier: first_at > 0,
        next_from,
        next_seq,
        eof: true,
        scrubbed: true,
        session_token: "fake-token".into(),
        ..TranscriptResponse::default()
    }
}

fn handle_request(
    inner: &Arc<Inner>,
    conn: u64,
    writer: &Arc<Mutex<UnixStream>>,
    req: ControlRequest,
) {
    let id = req.id;
    let ok = |st: &State, data: Option<serde_json::Value>| ControlResponse {
        id,
        ok: true,
        bus_instance: st.bus_instance.clone(),
        host_ver: st.host_ver,
        error: String::new(),
        data: data.map(|d| serde_json::value::to_raw_value(&d).expect("raw")),
    };
    match req.op {
        ControlOp::Hello { client } => {
            let (line, req_log) = {
                let mut st = inner.lock();
                st.hellos += 1;
                let hello = ControlHelloData {
                    local_host: st.local_host.clone(),
                    bus_instance: st.bus_instance.clone(),
                    host_ver: st.host_ver,
                    stream_socket: st.stream_socket.clone(),
                    capabilities: [
                        "rpc",
                        "events",
                        "focus",
                        "transcript",
                        "events_unsubscribe",
                        "practice",
                        "roster",
                    ]
                    .into_iter()
                    .filter(|c| st.offers_roster || *c != "roster")
                    .filter(|c| !(st.no_unsubscribe && *c == "events_unsubscribe"))
                    .filter(|c| !(st.no_practice && *c == "practice"))
                    .map(str::to_string)
                    .collect(),
                };
                let data = serde_json::to_value(&hello).expect("hello json");
                (
                    reply_line(&ok(&st, Some(data))),
                    st.daemon.requests_log.clone(),
                )
            };
            append_jsonl(
                inner,
                req_log.as_ref(),
                &serde_json::json!({ "op": "hello", "client": client }),
            );
            send(writer, &line);
        }
        ControlOp::EventsSubscribe { hosts } => {
            let (line, ev, req_log) = {
                let mut st = inner.lock();
                st.subscribers.retain(|(c, _, _)| *c != conn);
                st.subscribers
                    .push((conn, Arc::clone(writer), hosts.clone()));
                let line = reply_line(&ok(&st, None));
                let connected = ControlEvent {
                    ev: CONTROL_EV_BUS.to_string(),
                    bus_instance: st.bus_instance.clone(),
                    host_ver: st.host_ver,
                    event: KindedEvent::Connected {
                        reason: CONNECTED_START.to_string(),
                        at: agent_wire::Time::zero(),
                    },
                };
                let mut ev = serde_json::to_vec(&connected).expect("event json");
                ev.push(b'\n');
                (line, ev, st.daemon.requests_log.clone())
            };
            append_jsonl(
                inner,
                req_log.as_ref(),
                &serde_json::json!({ "op": "events_subscribe", "hosts": hosts }),
            );
            send(writer, &line);
            send(writer, &ev);
        }
        ControlOp::EventsUnsubscribe => {
            let (line, req_log) = {
                let mut st = inner.lock();
                let resp = if st.no_unsubscribe {
                    ControlResponse {
                        id,
                        ok: false,
                        error: "unknown op events_unsubscribe".into(),
                        ..ControlResponse::default()
                    }
                } else {
                    st.subscribers.retain(|(c, _, _)| *c != conn);
                    ok(&st, None)
                };
                (reply_line(&resp), st.daemon.requests_log.clone())
            };
            append_jsonl(
                inner,
                req_log.as_ref(),
                &serde_json::json!({ "op": "events_unsubscribe" }),
            );
            send(writer, &line);
        }
        op @ (ControlOp::FocusSet { .. } | ControlOp::FocusClear { .. }) => {
            let is_focus_set = matches!(op, ControlOp::FocusSet { .. });
            let (req_log, focus_log, reject_flag, hold_flag) = {
                let st = inner.lock();
                (
                    st.daemon.requests_log.clone(),
                    st.daemon.focus_log.clone(),
                    st.daemon.reject_focus_flag.clone(),
                    st.daemon.hold_focus_flag.clone(),
                )
            };
            let reject = is_focus_set && reject_flag.as_ref().is_some_and(|p| p.exists());
            let hold = hold_flag.as_ref().is_some_and(|p| p.exists());
            let mut rec = serde_json::to_value(&op).unwrap_or(serde_json::Value::Null);
            if reject {
                if let Some(map) = rec.as_object_mut() {
                    map.insert("rejected".into(), serde_json::Value::Bool(true));
                }
            }
            let maybe_send = {
                let mut st = inner.lock();
                st.focus.push(op);
                let resp = if reject {
                    ControlResponse {
                        id,
                        ok: false,
                        error: "focus rejected (smoke)".into(),
                        ..ControlResponse::default()
                    }
                } else {
                    ok(&st, None)
                };
                let line = reply_line(&resp);
                if hold {
                    st.held.push((Arc::clone(writer), line));
                    None
                } else {
                    Some(line)
                }
            };
            append_jsonl(inner, req_log.as_ref(), &rec);
            append_jsonl(inner, focus_log.as_ref(), &rec);
            if let Some(line) = maybe_send {
                send(writer, &line);
            }
        }
        ControlOp::Rpc {
            target,
            rpc,
            payload,
        } => {
            let logged_payload = payload.clone().unwrap_or_else(|| serde_json::json!({}));
            let payload = payload.unwrap_or(serde_json::Value::Null);
            let (req_log, daemon_enabled, view_path, tx_tail, tx_earlier, rpc_err, local_host) = {
                let mut st = inner.lock();
                st.requests.push(Recorded {
                    target: target.clone(),
                    rpc: rpc.clone(),
                    payload: payload.clone(),
                });
                (
                    st.daemon.requests_log.clone(),
                    st.daemon.enabled,
                    st.daemon.view_path.clone(),
                    st.daemon.transcript_tail.clone(),
                    st.daemon.transcript_earlier.clone(),
                    st.daemon.rpc_errors.get(&rpc).cloned(),
                    st.local_host.clone(),
                )
            };
            append_jsonl(
                inner,
                req_log.as_ref(),
                &serde_json::json!({
                    "op": "rpc",
                    "target": target,
                    "rpc": rpc,
                    "payload": logged_payload,
                }),
            );
            let view_fixture = if daemon_enabled && (rpc == "view" || rpc == "transcript") {
                Some(read_view_fixture(view_path.as_ref(), &local_host))
            } else {
                None
            };
            let mut st = inner.lock();
            let answer: Result<serde_json::Value, String> = if let Some(msg) = rpc_err {
                Err(msg)
            } else {
                match rpc.as_str() {
                    "view"
                        if st.practice_read_error.is_some()
                            && payload["only"]
                                .as_array()
                                .is_some_and(|a| a.iter().any(|s| s == "practice")) =>
                    {
                        Err(st.practice_read_error.clone().unwrap_or_default())
                    }
                    "view" => {
                        if let Some(view) = view_fixture.as_ref() {
                            Ok(
                                serde_json::to_value(filter_view(view, &st.local_host, &payload))
                                    .expect("view json"),
                            )
                        } else {
                            Ok(serde_json::to_value(view_for(&st, &payload)).expect("view json"))
                        }
                    }
                    "transcript" => {
                        if daemon_enabled {
                            let agent = payload
                                .get("agent")
                                .and_then(serde_json::Value::as_str)
                                .filter(|s| !s.is_empty())
                                .or_else(|| {
                                    payload
                                        .get("session_id")
                                        .and_then(serde_json::Value::as_str)
                                        .filter(|s| !s.is_empty())
                                })
                                .unwrap_or_default()
                                .to_string();
                            let until = payload.get("until").and_then(serde_json::Value::as_i64);
                            let src = if until.is_some_and(|u| u >= 0) && tx_earlier.is_some() {
                                tx_earlier.as_deref()
                            } else {
                                tx_tail.as_deref()
                            };
                            match src {
                                Some(src_path) => {
                                    let view = view_fixture.as_ref().expect("view fixture");
                                    let page = parse_transcript_fixture(
                                        src_path,
                                        tx_tail.as_ref(),
                                        view,
                                        &agent,
                                    );
                                    Ok(serde_json::to_value(page).expect("page json"))
                                }
                                None => Err(format!("no transcript fixture for \"{agent}\"")),
                            }
                        } else {
                            let key = match payload["session_id"].as_str().filter(|s| !s.is_empty())
                            {
                                Some(sid) => unqualified(sid),
                                None => payload["agent"].as_str().unwrap_or_default().to_string(),
                            };
                            let agent = key.clone();
                            match st.transcripts.get_mut(&key) {
                                Some(q) => {
                                    let page = if q.len() > 1 {
                                        q.pop_front()
                                    } else {
                                        q.front().cloned()
                                    };
                                    page.expect("queued page")
                                        .map(|p| serde_json::to_value(p).expect("page json"))
                                }
                                None => Err(format!(
                                    "no agent named \"{agent}\" on host {}",
                                    st.local_host
                                )),
                            }
                        }
                    }
                    other => match st.replies.get_mut(other) {
                        Some(q) => {
                            if q.len() > 1 {
                                q.pop_front().expect("queued reply")
                            } else {
                                q.front().cloned().expect("queued reply")
                            }
                        }
                        None => Ok(serde_json::Value::Null),
                    },
                }
            };
            let resp = match answer {
                Ok(v) => ok(&st, (!v.is_null()).then_some(v)),
                Err(e) => ControlResponse {
                    id,
                    ok: false,
                    error: e,
                    ..ControlResponse::default()
                },
            };
            let line = reply_line(&resp);
            if st.hold {
                st.held.push((Arc::clone(writer), line));
                return;
            }
            drop(st);
            send(writer, &line);
        }
    }
}

/// The view as the bus answers this request: hosts, `local`, departed and `only` applied.
fn view_for(st: &State, payload: &serde_json::Value) -> ManageView {
    filter_view(&st.view, &st.local_host, payload)
}

fn filter_view(base: &ManageView, local_host: &str, payload: &serde_json::Value) -> ManageView {
    let mut view = base.clone();
    if view.host.is_empty() {
        view.host = local_host.to_string();
    }
    let hosts: Vec<String> = payload["hosts"]
        .as_array()
        .map(|a| {
            a.iter()
                .filter_map(|h| h.as_str().map(str::to_string))
                .collect()
        })
        .unwrap_or_default();
    let local = payload["local"].as_bool().unwrap_or(false);
    let departed = payload["departed"].as_bool().unwrap_or(false);
    let only: Vec<Slice> = serde_json::from_value(payload["only"].clone()).unwrap_or_default();
    view.hosts.retain(|h| {
        (!local || h.host == local_host) && (hosts.is_empty() || hosts.contains(&h.host))
    });
    let host_only = agent_wire::host_slices(&only);
    for hv in &mut view.hosts {
        if !departed {
            hv.agents.retain(|a| a.live);
        }
        if !only.is_empty() {
            hv.retain_slices(&host_only);
            hv.slices.clone_from(&host_only);
        } else {
            // `practice` and `roster` are opt-in: an empty `only` (every slice) leaves them
            // out, as the bus does.
            hv.practice = None;
            hv.roster = None;
        }
    }
    if !only.is_empty() && !only.contains(&Slice::Tasks) {
        view.tasks.clear();
    }
    view
}

/// A session id without its `harness:` qualifier (the key tests use).
fn unqualified(sid: &str) -> String {
    sid.split_once(':').map_or(sid, |(_, id)| id).to_string()
}

fn peer_closed(conn: &mut UnixStream, wait: Duration) -> bool {
    let _ = conn.set_read_timeout(Some(wait));
    let mut buf = [0u8; 1];
    match conn.read(&mut buf) {
        Ok(0) => true,
        Ok(_) => false,
        Err(e)
            if matches!(
                e.kind(),
                std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut
            ) =>
        {
            false
        }
        Err(_) => true,
    }
}

fn serve_stream(inner: &Arc<Inner>, mut conn: UnixStream) {
    let mut reader = BufReader::new(conn.try_clone().expect("fake bus clone"));
    let mut first = String::new();
    if reader.read_line(&mut first).unwrap_or(0) == 0 {
        return;
    }
    let req_v: serde_json::Value = serde_json::from_str(&first).unwrap_or_default();
    let op = req_v["op"].as_str().unwrap_or_default();
    let daemon_enabled = inner.lock().daemon.enabled;

    if daemon_enabled && op == "watch_links" {
        if (&conn)
            .write_all(b"{\"ev\":\"bus\",\"up\":true}\n")
            .is_err()
        {
            return;
        }
        while !inner.stopped.load(Ordering::SeqCst) && inner.lock().up {
            if peer_closed(&mut conn, Duration::from_millis(100)) {
                return;
            }
        }
        return;
    }

    if daemon_enabled && op == "probe" {
        let _ = (&conn).write_all(b"{\"ok\":true}\n");
        return;
    }

    if daemon_enabled && !op.is_empty() && op != "dial" {
        let err = serde_json::json!({
            "ok": false,
            "code": "bad_request",
            "message": format!("unknown op {op:?}"),
        });
        if let Ok(mut line) = serde_json::to_vec(&err) {
            line.push(b'\n');
            let _ = (&conn).write_all(&line);
        }
        return;
    }

    let host = req_v["host"].as_str().unwrap_or_default().to_string();
    let service = req_v["service"].as_str().unwrap_or_default().to_string();

    if daemon_enabled {
        let local_host = inner.lock().local_host.clone();
        if !host.is_empty() && host != local_host {
            let err = serde_json::json!({
                "ok": false,
                "code": "no_host",
                "message": format!("host {host} is not linked"),
            });
            if let Ok(mut line) = serde_json::to_vec(&err) {
                line.push(b'\n');
                let _ = (&conn).write_all(&line);
            }
            return;
        }
    }

    let key = service
        .strip_prefix(agent_wire::TRANSCRIPT_SESSION_SERVICE_PREFIX)
        .map(unqualified)
        .or_else(|| service.strip_prefix("transcript/").map(str::to_string));
    let Some(agent) = key else {
        let _ = (&conn)
            .write_all(b"{\"ok\":false,\"code\":\"not_found\",\"message\":\"no service\"}\n");
        return;
    };

    let mut start = String::new();
    if reader.read_line(&mut start).unwrap_or(0) == 0 {
        return;
    }
    let start_val: serde_json::Value = serde_json::from_str(&start).unwrap_or_default();

    let (mute, req_log, follow_path) = {
        let mut st = inner.lock();
        let mute = st.mute_dials;
        st.dials.push(StreamDial {
            host: host.clone(),
            service: service.clone(),
            start: start_val.clone(),
        });
        st.streams
            .entry(agent.clone())
            .or_default()
            .push(conn.try_clone().expect("fake bus clone"));
        if let Ok(c) = conn.try_clone() {
            st.conns.push(c);
        }
        (
            mute,
            st.daemon.requests_log.clone(),
            st.daemon.transcript_follow.clone(),
        )
    };
    if daemon_enabled {
        let agent_field = service
            .split_once('/')
            .map_or(agent.as_str(), |(_, rest)| rest);
        append_jsonl(
            inner,
            req_log.as_ref(),
            &serde_json::json!({
                "op": "stream_dial",
                "host": host,
                "service": service,
                "agent": agent_field,
                "start": start_val,
            }),
        );
    }
    if !mute && (&conn).write_all(b"{\"ok\":true}\n").is_err() {
        return;
    }
    inner.notify();

    if !daemon_enabled {
        return;
    }

    let from_off = start_val
        .get("from")
        .and_then(serde_json::Value::as_i64)
        .unwrap_or(-1);
    let from_seq = start_val
        .get("from_seq")
        .and_then(serde_json::Value::as_i64)
        .unwrap_or(-1);
    let mut offset: u64 = 0;

    while !inner.stopped.load(Ordering::SeqCst) && inner.lock().up {
        if peer_closed(&mut conn, Duration::from_millis(30)) {
            return;
        }
        let Some(ref path) = follow_path else {
            continue;
        };
        let Ok(meta) = std::fs::metadata(path) else {
            continue;
        };
        let size = meta.len();
        if size < offset {
            offset = 0;
        }
        if size == offset {
            continue;
        }
        let Ok(mut fh) = std::fs::File::open(path) else {
            continue;
        };
        if fh.seek(SeekFrom::Start(offset)).is_err() {
            continue;
        }
        let mut data = Vec::new();
        if fh.read_to_end(&mut data).is_err() {
            continue;
        }
        let Some(last_nl) = data.iter().rposition(|&b| b == b'\n') else {
            continue;
        };
        let chunk = &data[..=last_nl];
        offset += chunk.len() as u64;

        for raw in chunk.split(|&b| b == b'\n') {
            let Ok(text) = std::str::from_utf8(raw) else {
                continue;
            };
            let trimmed = text.trim();
            if trimmed.is_empty() {
                continue;
            }
            let Ok(mut obj) = serde_json::from_str::<serde_json::Value>(trimmed) else {
                continue;
            };
            let Some(map) = obj.as_object_mut() else {
                continue;
            };
            if !map.contains_key("type") {
                map.insert("type".into(), serde_json::Value::String("event".into()));
            }
            let is_event = map.get("type").and_then(serde_json::Value::as_str) == Some("event");
            if is_event && from_off >= 0 {
                if let Some(at) = map.get("at").and_then(serde_json::Value::as_i64) {
                    let seq = map
                        .get("seq")
                        .and_then(serde_json::Value::as_i64)
                        .unwrap_or(-1);
                    if from_seq >= 0 {
                        if at < from_off || (at == from_off && seq <= from_seq) {
                            continue;
                        }
                    } else if at <= from_off {
                        continue;
                    }
                }
            }
            let Ok(mut line) = serde_json::to_vec(&obj) else {
                continue;
            };
            line.push(b'\n');
            if (&conn).write_all(&line).is_err() {
                return;
            }
        }
    }
}

fn poll_events_once(inner: &Arc<Inner>, events_path: &Path, offset: &mut u64) {
    let Ok(meta) = std::fs::metadata(events_path) else {
        return;
    };
    let size = meta.len();
    if size < *offset {
        *offset = 0;
    }
    if size == *offset {
        return;
    }
    let Ok(mut fh) = std::fs::File::open(events_path) else {
        return;
    };
    if fh.seek(SeekFrom::Start(*offset)).is_err() {
        return;
    }
    let mut data = Vec::new();
    if fh.read_to_end(&mut data).is_err() {
        return;
    }
    let Some(last_nl) = data.iter().rposition(|&b| b == b'\n') else {
        return;
    };
    let chunk = &data[..=last_nl];
    *offset += chunk.len() as u64;

    for raw in chunk.split(|&b| b == b'\n') {
        let Ok(text) = std::str::from_utf8(raw) else {
            continue;
        };
        let trimmed = text.trim();
        if trimmed.is_empty() {
            continue;
        }
        let Ok(mut event) = serde_json::from_str::<KindedEvent>(trimmed) else {
            continue;
        };
        if let KindedEvent::Connected { ref mut reason, .. } = event {
            if reason.is_empty() {
                *reason = CONNECTED_START.to_string();
            }
        }
        let host = event_host(&event);
        let (subs, line) = {
            let mut st = inner.lock();
            if !st.up {
                return;
            }
            st.host_ver += 1;
            let ev = ControlEvent {
                ev: CONTROL_EV_BUS.to_string(),
                bus_instance: st.bus_instance.clone(),
                host_ver: st.host_ver,
                event,
            };
            let mut line = serde_json::to_vec(&ev).expect("event json");
            line.push(b'\n');
            let subs: Vec<_> = st
                .subscribers
                .iter()
                .filter(|(_, _, hosts)| {
                    hosts.is_empty() || host.is_empty() || hosts.contains(&host)
                })
                .map(|(_, w, _)| Arc::clone(w))
                .collect();
            (subs, line)
        };
        for w in subs {
            send(&w, &line);
        }
    }
}

fn flush_held_focus_if_released(inner: &Arc<Inner>) {
    let hold_flag = inner.lock().daemon.hold_focus_flag.clone();
    if hold_flag.as_ref().is_some_and(|p| p.exists()) {
        return;
    }
    let held = std::mem::take(&mut inner.lock().held);
    for (w, line) in held {
        send(&w, &line);
    }
}

/// Runs the standalone fake bus daemon until `stop` becomes true (for `fake-bus` binary).
pub fn run_daemon(opts: DaemonOptions, stop: &AtomicBool) -> Result<(), String> {
    let inner = make_daemon_inner(&opts);
    run_daemon_with_inner(opts, stop, inner)
}

fn make_daemon_inner(opts: &DaemonOptions) -> Arc<Inner> {
    let bus_dir = std::path::absolute(&opts.bus_dir).unwrap_or_else(|_| opts.bus_dir.clone());
    let local_host = match opts.host.as_deref().filter(|s| !s.is_empty()) {
        Some(h) => h.to_string(),
        None => opts
            .view_path
            .as_ref()
            .filter(|p| p.exists())
            .and_then(|p| read_view_with_retry(p).ok())
            .map(|v| v.host)
            .filter(|h| !h.is_empty())
            .unwrap_or_else(|| "smoke".to_string()),
    };
    Arc::new(Inner {
        state: Mutex::new(State {
            local_host,
            offers_roster: true,
            daemon: DaemonConfig {
                enabled: true,
                ready_path: Some(bus_dir.join("ready")),
                view_path: opts.view_path.clone(),
                transcript_tail: opts.transcript_tail.clone(),
                transcript_earlier: opts.transcript_earlier.clone(),
                transcript_follow: opts.transcript_follow.clone(),
                reject_focus_flag: opts.reject_focus_flag.clone(),
                hold_focus_flag: opts.hold_focus_flag.clone(),
                requests_log: opts.requests_log.clone(),
                focus_log: opts.focus_log.clone(),
                rpc_errors: opts.rpc_errors.clone(),
            },
            ..State::default()
        }),
        changed: Condvar::new(),
        stopped: AtomicBool::new(false),
        observer: Mutex::new(None),
    })
}

fn run_daemon_with_inner(
    opts: DaemonOptions,
    stop: &AtomicBool,
    inner: Arc<Inner>,
) -> Result<(), String> {
    let bus_dir = std::path::absolute(&opts.bus_dir).unwrap_or_else(|_| opts.bus_dir.clone());
    let mut events_offset = opts
        .events_path
        .as_ref()
        .and_then(|p| std::fs::metadata(p).ok())
        .map_or(0, |m| m.len());

    // Wrap immediately in `ManuallyDrop` + a clean-shutdown guard so any early return or
    // panic tears down sockets without deleting the caller's `bus_dir`.
    struct DaemonGuard(std::mem::ManuallyDrop<FakeBus>);
    impl Drop for DaemonGuard {
        fn drop(&mut self) {
            self.0.inner.stopped.store(true, Ordering::SeqCst);
            self.0.go_down();
        }
    }

    let mut guard = DaemonGuard(std::mem::ManuallyDrop::new(FakeBus {
        dir: bus_dir,
        inner: Arc::clone(&inner),
        threads: Vec::new(),
    }));

    let mut is_down = opts.down_flag.as_ref().is_some_and(|p| p.exists());
    if !is_down {
        guard.0.try_come_up()?;
    }

    while !stop.load(Ordering::SeqCst) {
        let want_down = opts.down_flag.as_ref().is_some_and(|p| p.exists());
        if want_down && !is_down {
            guard.0.go_down();
            is_down = true;
        } else if !want_down && is_down {
            guard.0.try_come_up()?;
            is_down = false;
        }
        if !is_down {
            if let Some(ref events_path) = opts.events_path {
                poll_events_once(&inner, events_path, &mut events_offset);
            }
            flush_held_focus_if_released(&inner);
        }
        let st = inner.lock();
        if stop.load(Ordering::SeqCst) {
            break;
        }
        let _ = inner
            .changed
            .wait_timeout(st, Duration::from_millis(30))
            .unwrap_or_else(|e| e.into_inner());
    }

    drop(guard);
    Ok(())
}

#[cfg(test)]
mod daemon_tests {
    use super::*;

    struct ScratchDir(PathBuf);
    impl ScratchDir {
        fn new(tag: &str) -> Self {
            let dir = PathBuf::from(format!(
                "/tmp/wfb-d-{tag}-{}-{}",
                std::process::id(),
                SEQ.fetch_add(1, Ordering::SeqCst)
            ));
            let _ = std::fs::remove_dir_all(&dir);
            std::fs::create_dir_all(&dir).unwrap();
            Self(dir)
        }
    }
    impl Drop for ScratchDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    fn send_line(w: &mut UnixStream, v: serde_json::Value) {
        let mut b = serde_json::to_vec(&v).unwrap();
        b.push(b'\n');
        w.write_all(&b).unwrap();
    }

    fn read_json_line(r: &mut BufReader<UnixStream>) -> serde_json::Value {
        let mut line = String::new();
        let n = r.read_line(&mut line).unwrap();
        assert!(n > 0, "unexpected EOF");
        serde_json::from_str(&line).unwrap()
    }

    #[test]
    fn daemon_serves_view_events_focus_flags_and_transcript_follow() {
        let dir = ScratchDir::new("e2e");
        let bus_dir = dir.0.join("bus");
        let view_path = dir.0.join("view.json");
        let events_path = dir.0.join("events.jsonl");
        let tail_path = dir.0.join("tail.jsonl");
        let earlier_path = dir.0.join("earlier.jsonl");
        let follow_path = dir.0.join("follow.jsonl");
        let down_flag = dir.0.join("down");
        let hold_flag = dir.0.join("hold");
        let reject_flag = dir.0.join("reject");
        let req_log = dir.0.join("requests.jsonl");
        let focus_log = dir.0.join("focus.jsonl");

        std::fs::write(
            &view_path,
            serde_json::json!({
                "at": "2026-12-01T00:00:00Z",
                "host": "laptop-2",
                "hosts": [{
                    "host": "laptop-2",
                    "reachable": true,
                    "agents": [{"name": "coder", "live": true, "status": "idle"}],
                    "sessions": [{"session_id": "s1", "harness": "claude", "size": 2048, "agent": "coder"}]
                }]
            })
            .to_string(),
        )
        .unwrap();
        // Seed line must be skipped on startup.
        std::fs::write(&events_path, "{\"kind\":\"connected\"}\n").unwrap();
        std::fs::write(
            &tail_path,
            "{\"type\":\"session\",\"session_id\":\"s1\",\"harness\":\"claude\"}\n\
             {\"type\":\"event\",\"op\":\"add\",\"id\":\"ev1\",\"seq\":3,\"at\":500,\"kind\":\"say\",\"say\":{\"text\":\"hi\",\"final\":true}}\n",
        )
        .unwrap();
        std::fs::write(
            &earlier_path,
            "{\"type\":\"event\",\"op\":\"add\",\"id\":\"ev0\",\"seq\":1,\"at\":0,\"kind\":\"prompt\",\"prompt\":{\"text\":\"q\"}}\n",
        )
        .unwrap();
        std::fs::write(&follow_path, "").unwrap();

        let stop = Arc::new(AtomicBool::new(false));
        let stop_bg = Arc::clone(&stop);
        let opts = DaemonOptions {
            bus_dir: bus_dir.clone(),
            host: None,
            view_path: Some(view_path),
            events_path: Some(events_path.clone()),
            transcript_tail: Some(tail_path),
            transcript_earlier: Some(earlier_path),
            transcript_follow: Some(follow_path.clone()),
            down_flag: Some(down_flag.clone()),
            reject_focus_flag: Some(reject_flag.clone()),
            hold_focus_flag: Some(hold_flag.clone()),
            requests_log: Some(req_log.clone()),
            focus_log: Some(focus_log.clone()),
            rpc_errors: HashMap::from([("boom".to_string(), "boom err".to_string())]),
        };
        let inner = make_daemon_inner(&opts);
        let inner_bg = Arc::clone(&inner);
        let handle =
            thread::spawn(move || run_daemon_with_inner(opts, &stop_bg, inner_bg).unwrap());

        let wait_inner = |what: &str, pred: &dyn Fn(&State) -> bool| {
            let deadline = Instant::now() + CEILING;
            let mut st = inner.lock();
            while !pred(&st) {
                let left = deadline.saturating_duration_since(Instant::now());
                assert!(!left.is_zero(), "timed out waiting for {what}");
                st = inner
                    .changed
                    .wait_timeout(st, left)
                    .unwrap_or_else(|e| e.into_inner())
                    .0;
            }
        };

        wait_inner("bus ready", &|st| st.up && bus_dir.join("ready").exists());

        let mut ctrl = UnixStream::connect(bus_dir.join("control.sock")).unwrap();
        ctrl.set_read_timeout(Some(CEILING)).unwrap();
        let mut cr = BufReader::new(ctrl.try_clone().unwrap());

        send_line(
            &mut ctrl,
            serde_json::json!({"id": 1, "op": "hello", "client": "wall"}),
        );
        let hello = read_json_line(&mut cr);
        assert_eq!(hello["ok"], true);
        assert_eq!(hello["data"]["local_host"], "laptop-2");

        send_line(
            &mut ctrl,
            serde_json::json!({"id": 2, "op": "events_subscribe", "hosts": []}),
        );
        assert_eq!(read_json_line(&mut cr)["ok"], true);
        assert_eq!(read_json_line(&mut cr)["kind"], "connected");

        // Appended status and message events arrive live (matching wall-smoke-agents & graph).
        OpenOptions::new()
            .append(true)
            .open(&events_path)
            .unwrap()
            .write_all(
                b"{\"kind\":\"status\",\"host\":\"laptop-2\",\"agent\":\"coder\",\"status\":\"processing\"}\n\
                  {\"kind\":\"message\",\"id\":4,\"msg\":\"laptop-2:3\",\"origin\":\"laptop-2\",\"from\":\"lead@laptop-2\",\"to\":\"coder@laptop-2\",\"at\":\"2026-11-28T17:12:04Z\",\"state\":\"held\",\"via\":\"bus\",\"preview\":\"lead: hi\"}\n",
            )
            .unwrap();
        inner.notify();
        let ev = read_json_line(&mut cr);
        assert_eq!(ev["kind"], "status");
        assert_eq!(ev["agent"], "coder");
        let msg_ev = read_json_line(&mut cr);
        assert_eq!(msg_ev["kind"], "message");
        assert_eq!(msg_ev["msg"], "laptop-2:3");

        // Transcript tail and earlier.
        send_line(
            &mut ctrl,
            serde_json::json!({"id": 3, "op": "rpc", "target": "", "rpc": "transcript", "payload": {"session_id": "claude:s1", "tail": true}}),
        );
        let tx = read_json_line(&mut cr);
        assert_eq!(tx["ok"], true);
        assert_eq!(tx["data"]["first_at"], 500);
        assert_eq!(tx["data"]["has_earlier"], true);

        send_line(
            &mut ctrl,
            serde_json::json!({"id": 4, "op": "rpc", "target": "", "rpc": "transcript", "payload": {"session_id": "claude:s1", "until": 500, "tail": true}}),
        );
        let tx_early = read_json_line(&mut cr);
        assert_eq!(tx_early["ok"], true);
        let tx_early_resp: TranscriptResponse =
            serde_json::from_value(tx_early["data"].clone()).unwrap();
        assert_eq!(tx_early_resp.first_at, 0);
        assert!(!tx_early_resp.has_earlier);

        // Configured RPC error.
        send_line(
            &mut ctrl,
            serde_json::json!({"id": 5, "op": "rpc", "target": "", "rpc": "boom"}),
        );
        let boom = read_json_line(&mut cr);
        assert_eq!(boom["ok"], false);
        assert_eq!(boom["error"], "boom err");

        // Reject & hold focus flags (and verify wall-smoke-focus.sh field shape).
        std::fs::write(&reject_flag, "").unwrap();
        send_line(
            &mut ctrl,
            serde_json::json!({"id": 6, "op": "focus_set", "client": "wall", "ns": "focus", "terminal": "t1", "for_bot": "voicebot"}),
        );
        let rej = read_json_line(&mut cr);
        assert_eq!(rej["ok"], false);
        std::fs::remove_file(&reject_flag).unwrap();

        std::fs::write(&hold_flag, "").unwrap();
        send_line(
            &mut ctrl,
            serde_json::json!({"id": 7, "op": "focus_set", "client": "wall", "ns": "focus", "terminal": "t2"}),
        );
        wait_inner("focus reply held", &|st| !st.held.is_empty());
        std::fs::remove_file(&hold_flag).unwrap();
        inner.notify();
        let held_reply = read_json_line(&mut cr);
        assert_eq!(held_reply["id"], 7);
        assert_eq!(held_reply["ok"], true);

        // Stream dial + live follow + probe + watch_links.
        let mut probe = UnixStream::connect(bus_dir.join("stream.sock")).unwrap();
        send_line(&mut probe, serde_json::json!({"op": "probe"}));
        let mut pr = BufReader::new(probe);
        assert_eq!(read_json_line(&mut pr)["ok"], true);

        let mut dial = UnixStream::connect(bus_dir.join("stream.sock")).unwrap();
        dial.set_read_timeout(Some(CEILING)).unwrap();
        let mut dr = BufReader::new(dial.try_clone().unwrap());
        send_line(
            &mut dial,
            serde_json::json!({"op": "dial", "host": "laptop-2", "service": "transcript-session/claude:s1"}),
        );
        send_line(&mut dial, serde_json::json!({"from": 500, "from_seq": 3}));
        assert_eq!(read_json_line(&mut dr)["ok"], true);
        OpenOptions::new()
            .append(true)
            .open(&follow_path)
            .unwrap()
            .write_all(b"{\"op\":\"add\",\"id\":\"ev1\",\"seq\":3,\"at\":500}\n{\"op\":\"add\",\"id\":\"ev2\",\"seq\":4,\"at\":600}\n")
            .unwrap();
        let streamed = read_json_line(&mut dr);
        assert_eq!(streamed["id"], "ev2");
        drop(dr);
        drop(dial);

        // Disconnect while up logs disconnect to focus_log.
        drop(cr);
        drop(ctrl);
        wait_inner("disconnect logged", &|st| {
            st.subscribers.is_empty()
                && std::fs::read_to_string(&focus_log)
                    .unwrap_or_default()
                    .contains("\"disconnect\"")
        });

        let focus_lines: Vec<serde_json::Value> = std::fs::read_to_string(&focus_log)
            .unwrap()
            .lines()
            .map(|l| serde_json::from_str(l).unwrap())
            .collect();
        assert_eq!(focus_lines[0]["op"], "focus_set");
        assert_eq!(focus_lines[0]["for_bot"], "voicebot");
        assert_eq!(focus_lines[0]["rejected"], true);
        assert_eq!(focus_lines[1]["op"], "focus_set");
        assert_eq!(focus_lines[1]["terminal"], "t2");
        assert_eq!(focus_lines[2]["op"], "disconnect");
        assert_eq!(focus_lines[2]["client"], "wall");

        // Down flag removes ready and sockets; clearing restores them.
        std::fs::write(&down_flag, "").unwrap();
        inner.notify();
        wait_inner("bus went down", &|st| {
            !st.up && !bus_dir.join("ready").exists()
        });
        std::fs::remove_file(&down_flag).unwrap();
        inner.notify();
        wait_inner("bus came back up", &|st| {
            st.up && bus_dir.join("ready").exists()
        });

        stop.store(true, Ordering::SeqCst);
        inner.notify();
        handle.join().unwrap();
        assert!(!bus_dir.join("ready").exists());
        assert!(std::fs::read_to_string(&req_log)
            .unwrap()
            .contains("stream_dial"));
    }
}
