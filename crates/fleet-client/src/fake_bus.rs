//! An in-process stand-in for `agent bus run`'s `control.sock` and `stream.sock`, for tests of
//! this crate and of its users (`test-support` feature). It speaks the real `agent-wire`
//! envelopes and records every request; tests drive it synchronously (no sleeps): set what the
//! bus would answer, push events, and wait on what the client asked.
//!
//! What it serves:
//! - `hello`, `events_subscribe` (answered, then a `connected` event);
//! - `rpc view` from [`FakeBus::set_view`] (hosts, `local`, `only` and `departed` applied as the
//!   bus applies them), `rpc transcript` from [`FakeBus::set_transcript`], and any other `rpc`
//!   from [`FakeBus::set_reply`] (default: `ok` with no data); transcripts and streams are keyed by
//!   session id without its harness qualifier (or by agent);
//! - `stream.sock` `transcript-session/<harness:id>` (and `transcript/<agent>`) dials, whose
//!   frames the test sends.

use std::collections::{HashMap, VecDeque};
use std::io::{BufRead as _, BufReader, Write as _};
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
    ManageView, Slice, TranscriptResponse, TranscriptStreamFrame, CONNECTED_START, CONTROL_EV_BUS,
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

#[derive(Default)]
struct State {
    up: bool,
    local_host: String,
    stream_socket: String,
    data_socket: Option<String>,
    bus_instance: String,
    host_ver: u64,
    view: ManageView,
    transcripts: HashMap<String, VecDeque<Result<TranscriptResponse, String>>>,
    replies: HashMap<String, VecDeque<Result<serde_json::Value, String>>>,
    requests: Vec<Recorded>,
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
    /// Whether `hello` offers `roster` (off by default: most tests read agents alone).
    offers_roster: bool,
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

    /// `<dir>/data.sock`.
    pub fn data_path(&self) -> PathBuf {
        self.dir.join("data.sock")
    }

    /// Configure the optional `data_socket` advertised in `hello` (`None` omits the field,
    /// matching legacy buses). Takes effect on the next `hello`.
    pub fn set_data_socket(&self, path: Option<PathBuf>) {
        self.inner.lock().data_socket = path.map(|p| p.to_string_lossy().into_owned());
    }

    /// This fake bus's instance id (new on every [`Self::come_up`]).
    pub fn bus_instance(&self) -> String {
        self.inner.lock().bus_instance.clone()
    }

    /// Binds both sockets (as the bus does: bind, listen, then `chmod`) with a new instance id.
    pub fn come_up(&mut self) {
        {
            let mut st = self.inner.lock();
            if st.up {
                return;
            }
            st.up = true;
            st.host_ver = 1;
            st.stream_socket = self.dir.join("stream.sock").to_string_lossy().into_owned();
            st.bus_instance = format!("fake-{}", SEQ.fetch_add(1, Ordering::SeqCst));
        }
        for (path, stream) in [(self.control_path(), false), (self.stream_path(), true)] {
            let _ = std::fs::remove_file(&path);
            let listener = UnixListener::bind(&path).expect("fake bus bind");
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600))
                .expect("fake bus chmod");
            let inner = Arc::clone(&self.inner);
            let path2 = path.clone();
            let handle = thread::Builder::new()
                .name("fake-bus-accept".into())
                .spawn(move || accept_loop(&inner, &listener, &path2, stream))
                .expect("fake bus accept thread");
            self.threads.push(handle);
        }
        self.inner.notify();
    }

    /// The bus goes away: both sockets are unlinked and every connection closes.
    pub fn go_down(&mut self) {
        let conns = {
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
            conns
        };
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

    /// How many connections subscribed to events right now.
    pub fn subscriber_count(&self) -> usize {
        self.inner.lock().subscribers.len()
    }

    /// How many `hello`s were answered.
    pub fn hellos(&self) -> usize {
        self.inner.lock().hellos
    }

    /// Whether `hello` offers `roster` (on: a bus that starts agents). Takes
    /// effect at the next `hello`.
    pub fn offer_roster(&self, offer: bool) {
        self.inner.lock().offers_roster = offer;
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
    for line in reader.lines() {
        let Ok(line) = line else { break };
        let Ok(req) = serde_json::from_str::<ControlRequest>(&line) else {
            continue;
        };
        handle_request(inner, id, &writer, req);
        inner.notify();
    }
    inner.lock().subscribers.retain(|(c, _, _)| *c != id);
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
        ControlOp::Hello { .. } => {
            let line = {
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
                        "transcript",
                        "events_unsubscribe",
                        "roster",
                    ]
                    .into_iter()
                    .filter(|c| st.offers_roster || *c != "roster")
                    .filter(|c| !(st.no_unsubscribe && *c == "events_unsubscribe"))
                    .map(str::to_string)
                    .collect(),
                };
                let mut data = serde_json::to_value(&hello).expect("hello json");
                if let Some(ds) = st.data_socket.as_deref().filter(|s| !s.is_empty()) {
                    if let Some(obj) = data.as_object_mut() {
                        obj.insert(
                            "data_socket".to_owned(),
                            serde_json::Value::String(ds.to_owned()),
                        );
                    }
                }
                reply_line(&ok(&st, Some(data)))
            };
            send(writer, &line);
        }
        ControlOp::EventsSubscribe { hosts } => {
            let (line, ev) = {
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
                (line, ev)
            };
            send(writer, &line);
            send(writer, &ev);
        }
        ControlOp::EventsUnsubscribe => {
            let line = {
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
                reply_line(&resp)
            };
            send(writer, &line);
        }
        ControlOp::FocusSet { .. } | ControlOp::FocusClear { .. } => {
            let resp = ControlResponse {
                id,
                ok: false,
                error: "focus is not served".into(),
                ..ControlResponse::default()
            };
            send(writer, &reply_line(&resp));
        }
        ControlOp::Rpc {
            target,
            rpc,
            payload,
        } => {
            let payload = payload.unwrap_or(serde_json::Value::Null);
            inner.lock().requests.push(Recorded {
                target,
                rpc: rpc.clone(),
                payload: payload.clone(),
            });
            let mut st = inner.lock();
            let answer: Result<serde_json::Value, String> = {
                match rpc.as_str() {
                    "view" => Ok(serde_json::to_value(view_for(&st, &payload)).expect("view json")),
                    "transcript" => {
                        let key = match payload["session_id"].as_str().filter(|s| !s.is_empty()) {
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
            // `roster` is opt-in: an empty `only` (every slice) leaves it out, as the bus does.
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

fn serve_stream(inner: &Arc<Inner>, conn: UnixStream) {
    let mut reader = BufReader::new(conn.try_clone().expect("fake bus clone"));
    let mut first = String::new();
    if reader.read_line(&mut first).unwrap_or(0) == 0 {
        return;
    }
    let req_v: serde_json::Value = serde_json::from_str(&first).unwrap_or_default();

    let host = req_v["host"].as_str().unwrap_or_default().to_string();
    let service = req_v["service"].as_str().unwrap_or_default().to_string();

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

    let mute = {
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
        mute
    };
    if !mute && (&conn).write_all(b"{\"ok\":true}\n").is_err() {
        return;
    }
    inner.notify();
}
