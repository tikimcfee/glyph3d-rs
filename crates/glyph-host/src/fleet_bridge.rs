//! Optional host-side fleet/agent status adapter (`ControlCommand::QueryAdapter { name: "fleet" }`)
//! mapping live terminal sessions to titlebar status pills and Command Palette quick-jump entries.
//!
//! Kept strictly inside `glyph-host` so `glyph-wm` and `glyph-port` remain 100% agent-agnostic.
//!
//! ## Transport and model
//! - [`fleet_client::ControlClient`] owns the one `<bus_dir>/control.sock` connection: the
//!   socket-parent and peer-UID checks, NDJSON framing, `hello`, the `events_subscribe` replay
//!   and the zero-timer `SocketWatcher` reconnect. This module never touches the socket.
//! - [`agent_manager_core::Model`] owns the fleet view and its ordering: `rpc view`
//!   (`Slice::Agents`) answers, pushed bus events (`Model::on_bus_at` with the event's
//!   `(bus_instance, host_ver)`) and the read sequence that keeps an older answer from replacing
//!   a newer one. This module only carries notes into it and projects its view.
//! - One worker thread (`glyph-fleet-bridge`) is the model's single writer. It blocks on a
//!   condvar until the client reports a note or a caller asks for a refresh: no timers, no
//!   polling. Queued events are bounded ([`MAX_QUEUED_EVENTS`]); past that they are dropped and
//!   the agents slice is read afresh.
//! - After every change the worker publishes a [`FleetAgent`] projection (live agents only) and
//!   calls the host's `wake`.
//! - Degrades to a zero-thread no-op when `GLYPH_NO_FLEET=1` (or `GLYPH_STAGE_NO_FLEET=1`) or
//!   when no bus installation is found at startup ([`discover_control_socket`]).
//! - **Namespace scope:** [`match_terminal_to_agent`] requires an exact match on the terminal's
//!   `termd_id` (or exact title match against an agent's session/name) to avoid false-positive
//!   status pills.

use std::collections::{HashMap, VecDeque};
use std::ffi::OsStr;
use std::os::unix::fs::FileTypeExt as _;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Condvar, Mutex, MutexGuard};
use std::thread::{self, JoinHandle};

use agent_manager_core::follow::{BusLine, Ended, HostRead, ViewRead};
use agent_manager_core::state::Effect;
use agent_manager_core::{Model, Slice, View};
use agent_wire::{
    ControlEvent, ControlHelloData, ControlOp, ControlResponse, ManageRequest, ManageViewRequest,
    OP_VIEW,
};
use fleet_client::{ControlClient, ControlNote, ControlSink};
use serde::{Deserialize, Deserializer, Serialize, Serializer};

/// Client name this bridge sends in `hello`.
const CLIENT_NAME: &str = "stage";

/// Most `rpc`s in flight on the connection at once (the bus refuses the 17th concurrent one on a
/// connection); the rest wait here, in order.
const MAX_RPC_IN_FLIGHT: usize = 12;

/// Bus events queued before the worker counts as too far behind to catch up one by one: past
/// this they are dropped and the agents slice is read afresh, as on a new subscription.
pub const MAX_QUEUED_EVENTS: usize = 2048;

/// Lifecycle state reported for a fleet agent.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum AgentStatus {
    Processing,
    Waiting,
    Idle,
    Ended,
    Unknown(String),
}

impl Default for AgentStatus {
    fn default() -> Self {
        Self::Unknown(String::new())
    }
}

impl AgentStatus {
    /// Parse a status label case-insensitively (`"processing"`, `"waiting"`, `"idle"`, `"ended"`).
    #[must_use]
    pub fn parse(raw: &str) -> Self {
        let trimmed = raw.trim();
        match trimmed.to_ascii_lowercase().as_str() {
            "processing" => Self::Processing,
            "waiting" => Self::Waiting,
            "idle" => Self::Idle,
            "ended" => Self::Ended,
            _ => Self::Unknown(trimmed.to_owned()),
        }
    }

    /// Canonical lowercase status string for wire serialization.
    #[must_use]
    pub fn as_str(&self) -> &str {
        match self {
            Self::Processing => "processing",
            Self::Waiting => "waiting",
            Self::Idle => "idle",
            Self::Ended => "ended",
            Self::Unknown(s) => s.as_str(),
        }
    }
}

impl Serialize for AgentStatus {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(self.as_str())
    }
}

impl<'de> Deserialize<'de> for AgentStatus {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let raw = String::deserialize(deserializer)?;
        Ok(Self::parse(&raw))
    }
}

/// One fleet agent entry projected from the fleet bus.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct FleetAgent {
    pub name: String,
    #[serde(default)]
    pub host: String,
    #[serde(default)]
    pub status: AgentStatus,
    #[serde(default)]
    pub session: String,
    #[serde(default)]
    pub backend: String,
}

/// Map an [`AgentStatus`] to a compact `(label, sRGB accent color)` titlebar status pill.
#[must_use]
pub fn status_pill(status: &AgentStatus) -> (String, [f32; 4]) {
    match status {
        AgentStatus::Processing => ("RUN".to_owned(), [0.22, 0.82, 0.56, 1.0]),
        AgentStatus::Waiting => ("WAIT".to_owned(), [0.95, 0.68, 0.18, 1.0]),
        AgentStatus::Idle => ("IDLE".to_owned(), [0.46, 0.64, 0.88, 1.0]),
        AgentStatus::Ended => ("END".to_owned(), [0.52, 0.54, 0.58, 1.0]),
        AgentStatus::Unknown(s) => {
            let truncated: String = s.trim().to_uppercase().chars().take(6).collect();
            let label = if truncated.is_empty() {
                "UNK".to_owned()
            } else {
                truncated
            };
            (label, [0.58, 0.60, 0.65, 1.0])
        }
    }
}

#[inline]
fn is_ident_char(ch: char) -> bool {
    ch.is_ascii_alphanumeric() || ch == '-' || ch == '_'
}

/// Returns `true` when `needle` occurs in `haystack` bounded on both sides by non-identifier
/// characters (or string edges), preventing prefix collisions like `"worker"` matching `"worker-2"`.
fn contains_identifier_token(haystack: &str, needle: &str) -> bool {
    if needle.is_empty() || needle.len() > haystack.len() {
        return false;
    }
    let mut start = 0;
    while let Some(rel) = haystack[start..].find(needle) {
        let idx = start + rel;
        let end = idx + needle.len();
        let before_ok = haystack[..idx]
            .chars()
            .next_back()
            .is_none_or(|c| !is_ident_char(c));
        let after_ok = haystack[end..]
            .chars()
            .next()
            .is_none_or(|c| !is_ident_char(c));
        if before_ok && after_ok {
            return true;
        }
        // Advance safely to the next UTF-8 character boundary.
        let step = haystack[idx..].chars().next().map_or(1, char::len_utf8);
        start = idx + step;
    }
    false
}

/// Match a terminal surface against known [`FleetAgent`] entries, optionally restricting to
/// `local_host` so local terminals never show a remote host's same-named agent status.
fn match_terminal_to_agent_scoped<'a>(
    agents: &'a [FleetAgent],
    local_host: Option<&str>,
    termd_id: Option<&str>,
    title: &str,
) -> Option<&'a FleetAgent> {
    let scope_ok = |a: &FleetAgent| match local_host.map(str::trim).filter(|s| !s.is_empty()) {
        Some(local) => a.host.is_empty() || a.host == local,
        None => true,
    };

    if let Some(tid) = termd_id.map(str::trim).filter(|s| !s.is_empty()) {
        if let Some(a) = agents
            .iter()
            .find(|a| scope_ok(a) && !a.session.is_empty() && a.session == tid)
        {
            return Some(a);
        }
        if let Some(stripped) = tid.strip_prefix("agent-") {
            if let Some(a) = agents
                .iter()
                .find(|a| scope_ok(a) && !a.name.is_empty() && a.name == stripped)
            {
                return Some(a);
            }
        }
        return agents
            .iter()
            .find(|a| scope_ok(a) && !a.name.is_empty() && a.name == tid);
    }

    let trimmed_title = title.trim();
    if trimmed_title.is_empty() {
        return None;
    }

    if let Some(a) = agents
        .iter()
        .find(|a| scope_ok(a) && !a.session.is_empty() && a.session == trimmed_title)
    {
        return Some(a);
    }
    if let Some(stripped) = trimmed_title.strip_prefix("agent-") {
        if let Some(a) = agents
            .iter()
            .find(|a| scope_ok(a) && !a.name.is_empty() && a.name == stripped)
        {
            return Some(a);
        }
    }
    agents
        .iter()
        .find(|a| scope_ok(a) && !a.name.is_empty() && a.name == trimmed_title)
}

/// Match a terminal surface against known [`FleetAgent`] entries.
///
/// Precedence:
/// 1. When an authoritative `termd_id` is present (any live `g3d-termd` terminal), match ONLY by
///    exact `termd_id` against `agent.session`, `agent-{agent.name}`, or `agent.name` — never fall
///    through to arbitrary window titles so user shells (`stage-*`) are never mislabeled.
/// 2. When `termd_id` is absent (offline/custom terminal), match ONLY by exact trimmed `title`
///    against `agent.session`, `agent-{agent.name}`, or `agent.name`.
#[must_use]
pub fn match_terminal_to_agent<'a>(
    agents: &'a [FleetAgent],
    termd_id: Option<&str>,
    title: &str,
) -> Option<&'a FleetAgent> {
    match_terminal_to_agent_scoped(agents, None, termd_id, title)
}

const MAX_BADGE_NAME_CHARS: usize = 24;

pub(crate) fn sanitize_badge_name(raw: &str) -> String {
    let cleaned: String = raw
        .chars()
        .filter(|c| !c.is_control())
        .collect::<String>()
        .trim()
        .to_owned();
    let count = cleaned.chars().count();
    if count <= MAX_BADGE_NAME_CHARS {
        return cleaned;
    }
    let mut truncated: String = cleaned.chars().take(MAX_BADGE_NAME_CHARS - 1).collect();
    truncated.push('…');
    truncated
}

/// Format a titlebar status pill for a matched [`FleetAgent`].
///
/// Uses compact labels (`RUN`, `WAIT`, `IDLE`, `END`) when the window `title` already names the
/// agent as a whole identifier token, and `"{name}: {short}"` otherwise (sanitized and capped).
#[must_use]
pub fn format_agent_badge(agent: &FleetAgent, title: &str) -> (String, [f32; 4]) {
    let (short, color) = status_pill(&agent.status);
    let safe_name = sanitize_badge_name(&agent.name);
    if safe_name.is_empty() || contains_identifier_token(title, &safe_name) {
        (short, color)
    } else {
        (format!("{safe_name}: {short}"), color)
    }
}

fn is_truthy_flag(val: &str) -> bool {
    matches!(val.trim().to_ascii_lowercase().as_str(), "1" | "true")
}

/// Pure, testable `<bus_dir>/control.sock` discovery matching [`discover_control_socket`]'s rules:
/// 1. Disabled (`None`) when `no_fleet` is `"1"` or `"true"`.
/// 2. Explicit `GLYPH_BUS_CONTROL_SOCKET` if non-empty (returned even before the socket exists so
///    the client connects once the bus binds; rejected only if an existing non-socket file
///    occupies that path).
/// 3. Beside an absolute `agent` program: [`fleet_client::control_socket_for`]
///    (`<agent dir>/.rmuxai/bus/control.sock`).
/// 4. `$HOME/.local/bin/.rmuxai/bus/control.sock` when `$HOME/.local/bin/.rmuxai` or
///    `$HOME/.local/bin/agent` exists (even if `control.sock` is not yet bound).
#[must_use]
pub fn discover_control_socket_with(
    no_fleet: Option<&str>,
    explicit_socket: Option<&OsStr>,
    agent_program: Option<&Path>,
    home_dir: Option<&Path>,
) -> Option<PathBuf> {
    if no_fleet.is_some_and(is_truthy_flag) {
        return None;
    }
    if let Some(explicit) = explicit_socket.filter(|s| !s.is_empty()) {
        let p = PathBuf::from(explicit);
        if let Ok(meta) = std::fs::symlink_metadata(&p) {
            if !meta.file_type().is_socket() {
                return None;
            }
        }
        return Some(p);
    }
    if let Some(program) = agent_program.filter(|p| p.is_absolute()) {
        return fleet_client::control_socket_for(program);
    }
    let local_bin = home_dir
        .filter(|p| !p.as_os_str().is_empty())?
        .join(".local/bin");
    let rmux_dir = local_bin.join(".rmuxai");
    (rmux_dir.is_dir() || local_bin.join("agent").is_file())
        .then(|| rmux_dir.join("bus").join(fleet_client::CONTROL_SOCKET_FILE))
}

/// Discover the optional fleet bus `control.sock` from the environment and the installed `agent`
/// program ([`fleet_client::find_agent_binary`]).
///
/// Returns `None` (zero-thread no-op) when `GLYPH_NO_FLEET` (or `GLYPH_STAGE_NO_FLEET`) is
/// `"1"`/`"true"` or when no fleet bus installation is present.
#[must_use]
pub fn discover_control_socket() -> Option<PathBuf> {
    let no_fleet = std::env::var("GLYPH_NO_FLEET")
        .ok()
        .filter(|v| !v.trim().is_empty())
        .or_else(|| std::env::var("GLYPH_STAGE_NO_FLEET").ok());
    let explicit_socket = std::env::var_os("GLYPH_BUS_CONTROL_SOCKET");
    let agent_program = fleet_client::find_agent_binary();
    let home_dir = std::env::var_os("HOME").map(PathBuf::from);
    discover_control_socket_with(
        no_fleet.as_deref(),
        explicit_socket.as_deref(),
        Some(&agent_program),
        home_dir.as_deref(),
    )
}

/// Live agents of the local host (even across a transient failed read) plus every reachable peer
/// host in `view`, in the model's order.
fn project_agents(view: &View, local_host: Option<&str>) -> Vec<FleetAgent> {
    let local = local_host.filter(|h| !h.is_empty());
    view.hosts
        .iter()
        .filter(|hv| hv.reachable || local.is_some_and(|l| hv.host == l))
        .flat_map(|hv| {
            hv.agents
                .iter()
                .filter(|a| a.live && !a.name.trim().is_empty())
                .map(move |a| FleetAgent {
                    name: a.name.trim().to_owned(),
                    host: hv.host.clone(),
                    status: AgentStatus::parse(&a.status),
                    session: a.session.clone(),
                    backend: a.backend.clone(),
                })
        })
        .collect()
}

/// What the worker publishes for the window thread.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
struct SharedState {
    agents: Vec<FleetAgent>,
    local_host: Option<String>,
    connected: bool,
    last_error: Option<String>,
    stream_socket: Option<PathBuf>,
}

/// One item queued for the worker in strict FIFO order.
enum InboxItem {
    Note(ControlNote),
    EventsDropped,
}

/// What wakes the worker.
#[derive(Default)]
struct Inbox {
    notes: VecDeque<InboxItem>,
    /// `ControlNote::Event`s in `notes` (bounded by [`MAX_QUEUED_EVENTS`]).
    queued_events: usize,
    refresh: bool,
    stopped: bool,
}

/// Queues a client note. Events past [`MAX_QUEUED_EVENTS`] are all stripped and replaced with a
/// single [`InboxItem::EventsDropped`] appended at the back of the queue (preserving strict FIFO
/// ordering relative to earlier `Up`, `Down`, and `Reply` notes).
fn queue_note(inbox: &mut Inbox, note: ControlNote) {
    if !matches!(note, ControlNote::Event(_)) {
        inbox.notes.push_back(InboxItem::Note(note));
        return;
    }
    if inbox.queued_events >= MAX_QUEUED_EVENTS {
        inbox
            .notes
            .retain(|n| !matches!(n, InboxItem::Note(ControlNote::Event(_))));
        inbox.queued_events = 0;
        if !matches!(inbox.notes.back(), Some(InboxItem::EventsDropped)) {
            inbox.notes.push_back(InboxItem::EventsDropped);
        }
        return;
    }
    inbox.queued_events += 1;
    inbox.notes.push_back(InboxItem::Note(note));
}

struct Shared {
    state: Mutex<SharedState>,
    inbox: Mutex<Inbox>,
    ready: Condvar,
}

impl Shared {
    fn new(state: SharedState) -> Self {
        Self {
            state: Mutex::new(state),
            inbox: Mutex::new(Inbox::default()),
            ready: Condvar::new(),
        }
    }

    fn state(&self) -> MutexGuard<'_, SharedState> {
        self.state.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn inbox(&self) -> MutexGuard<'_, Inbox> {
        self.inbox.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn push_note(&self, note: ControlNote) {
        queue_note(&mut self.inbox(), note);
        self.ready.notify_one();
    }

    fn ask_refresh(&self) {
        self.inbox().refresh = true;
        self.ready.notify_one();
    }

    fn stop(&self) {
        self.inbox().stopped = true;
        self.ready.notify_one();
    }
}

/// What the worker needs of the bus connection: [`ControlClient`] in production, a scripted
/// stand-in in tests that drive the model's ordering without a socket.
trait BusPort {
    fn request(&self, op: ControlOp) -> Result<u64, String>;
    fn subscribe(&self, hosts: Vec<String>);
}

impl BusPort for Arc<ControlClient> {
    fn request(&self, op: ControlOp) -> Result<u64, String> {
        ControlClient::request(self, op)
    }

    fn subscribe(&self, hosts: Vec<String>) {
        // `false` means already subscribed (or down: the next connection replays it).
        let _ = ControlClient::subscribe(self, hosts);
    }
}

/// An `rpc view` in flight.
enum Pending {
    Full(ViewRead),
    Host(HostRead),
}

/// The `rpc view` payload for `slices` of `hosts` (empty: every host the bus follows).
fn view_payload(slices: &[Slice], fresh: bool, hosts: Vec<String>) -> serde_json::Value {
    let req = ManageViewRequest {
        manage: ManageRequest {
            only: slices.to_vec(),
            fresh,
            ..ManageRequest::default()
        },
        hosts,
        local: false,
    };
    serde_json::to_value(req).unwrap_or(serde_json::Value::Null)
}

/// The model's single writer: carries client notes into [`Model`] and its effects out as
/// `rpc view` requests.
struct Worker<B: BusPort> {
    bus: B,
    model: Model,
    pending: HashMap<u64, Pending>,
    deferred: VecDeque<(serde_json::Value, Pending)>,
    hello: Option<ControlHelloData>,
    down_reason: Option<String>,
    closing_reason: Option<String>,
    shared: Arc<Shared>,
    wake: Arc<dyn Fn() + Send + Sync>,
}

impl<B: BusPort> Worker<B> {
    fn new(bus: B, shared: Arc<Shared>, wake: Arc<dyn Fn() + Send + Sync>) -> Self {
        let mut model = Model::with_slices([Slice::Agents]);
        // Follow from the start; the first read comes with the subscription's `connected` event.
        let _ = model.start_follow();
        Self {
            bus,
            model,
            pending: HashMap::new(),
            deferred: VecDeque::new(),
            hello: None,
            down_reason: None,
            closing_reason: None,
            shared,
            wake,
        }
    }

    fn handle_note(&mut self, note: ControlNote) {
        match note {
            ControlNote::Up(hello) => {
                self.model.bus_started();
                self.hello = Some(hello);
                self.down_reason = None;
                self.closing_reason = None;
                // The client replays this on every reconnect; the bus answers each subscription
                // with a `connected` event, which reads the agents slice.
                self.bus.subscribe(self.model.follow_hosts());
            }
            ControlNote::Down(reason) => {
                let was_up = self.hello.take().is_some();
                let effective_reason = self.closing_reason.take().unwrap_or(reason);
                let _ = self.model.bus_ended(&Ended {
                    why: effective_reason.clone(),
                    connected: was_up,
                });
                self.down_reason = Some(effective_reason);
            }
            ControlNote::Reply(resp) => self.handle_reply(resp),
            ControlNote::Event(ev) => self.on_event(&ev),
            ControlNote::Closing(c) => {
                let msg = if c.message.is_empty() {
                    format!("control.sock closing ({})", c.reason)
                } else {
                    format!("control.sock closing ({}): {}", c.reason, c.message)
                };
                log::warn!("glyph-host: {msg}");
                self.closing_reason = Some(msg);
            }
            ControlNote::FocusAnswered => {}
        }
        self.publish();
    }

    fn on_event(&mut self, ev: &ControlEvent) {
        let Some(line) = BusLine::from_kinded(&ev.event) else {
            return;
        };
        let eff = self.model.on_bus_at(&line, &ev.bus_instance, ev.host_ver);
        self.dispatch(eff);
    }

    /// A caller's refresh: read the agents slice using the bus's cached view (`fresh: false`).
    fn refresh(&mut self) {
        self.dispatch(Effect::Refresh {
            slices: vec![Slice::Agents],
            fresh: false,
        });
        self.publish();
    }

    /// Events were dropped for coming faster than they were handled: read afresh, as a new
    /// subscription does.
    fn resync(&mut self) {
        log::warn!("glyph-host: too many fleet events queued; dropped them and reading afresh");
        let eff = self.model.on_bus(&BusLine::Connected);
        self.dispatch(eff);
        self.publish();
    }

    fn dispatch(&mut self, eff: Effect) {
        match eff {
            // `Run` jobs belong to the manager's CLI runner; task and decision items are slices
            // this bridge never wants.
            Effect::None | Effect::Run(_) | Effect::ReadItems(_) => {}
            Effect::Refresh { slices, fresh } => {
                if let Some(read) = self.model.begin_refresh_with(&slices, fresh) {
                    let payload = view_payload(&read.slices, read.fresh, Vec::new());
                    self.request(payload, Pending::Full(read));
                }
            }
            Effect::ReadHosts(reads) => {
                for read in reads {
                    let payload = view_payload(&read.slices, read.fresh, vec![read.host.clone()]);
                    self.request(payload, Pending::Host(read));
                }
            }
            Effect::RestartFollow { hosts } => self.bus.subscribe(hosts),
            Effect::Batch(effects) => {
                for e in effects {
                    self.dispatch(e);
                }
            }
        }
    }

    /// Sends one `rpc view` (or queues it while [`MAX_RPC_IN_FLIGHT`] are out); an immediate
    /// failure (bus down) completes the read with it.
    fn request(&mut self, payload: serde_json::Value, pending: Pending) {
        if self.pending.len() >= MAX_RPC_IN_FLIGHT {
            self.deferred.push_back((payload, pending));
            return;
        }
        let sent = self.bus.request(ControlOp::Rpc {
            target: String::new(),
            rpc: OP_VIEW.to_owned(),
            payload: Some(payload),
        });
        match sent {
            Ok(id) => {
                self.pending.insert(id, pending);
            }
            Err(e) => self.complete(pending, Err(e)),
        }
    }

    fn handle_reply(&mut self, resp: ControlResponse) {
        let Some(pending) = self.pending.remove(&resp.id) else {
            return;
        };
        let result = if resp.ok {
            match resp.data {
                Some(raw) => serde_json::from_str::<View>(raw.get())
                    .map_err(|e| format!("the bus's `view` answer didn't parse: {e}")),
                None => Err("the bus answered `view` without data".to_owned()),
            }
        } else {
            Err(resp.error)
        };
        self.complete(pending, result);
        while self.pending.len() < MAX_RPC_IN_FLIGHT {
            let Some((payload, pending)) = self.deferred.pop_front() else {
                break;
            };
            self.request(payload, pending);
        }
    }

    fn complete(&mut self, pending: Pending, result: Result<View, String>) {
        let now = chrono::Utc::now();
        let eff = match pending {
            Pending::Full(read) => self.model.full_read_done(&read, result, now),
            Pending::Host(read) => self.model.host_read_done(&read, result, now),
        };
        self.dispatch(eff);
    }

    /// Projects the model for the window thread, waking it when anything changed.
    fn publish(&self) {
        let hello = self.hello.as_ref();
        let local_host = hello
            .map(|h| h.local_host.as_str())
            .filter(|h| !h.is_empty())
            .or_else(|| Some(self.model.view.host.as_str()).filter(|h| !h.is_empty()))
            .map(str::to_owned);
        let next = SharedState {
            agents: project_agents(&self.model.view, local_host.as_deref()),
            local_host,
            connected: hello.is_some(),
            last_error: self
                .down_reason
                .clone()
                .or_else(|| self.model.load_error.clone()),
            stream_socket: hello
                .map(|h| h.stream_socket.as_str())
                .filter(|s| !s.is_empty())
                .map(PathBuf::from),
        };
        let changed = {
            let mut state = self.shared.state();
            if *state == next {
                false
            } else {
                *state = next;
                true
            }
        };
        if changed {
            (self.wake)();
        }
    }
}

enum Work {
    Stop,
    Note(ControlNote),
    EventsDropped,
    Refresh,
}

fn next_work(shared: &Shared) -> Work {
    let mut inbox = shared.inbox();
    loop {
        if inbox.stopped {
            return Work::Stop;
        }
        if let Some(item) = inbox.notes.pop_front() {
            return match item {
                InboxItem::Note(note) => {
                    if matches!(note, ControlNote::Event(_)) {
                        inbox.queued_events = inbox.queued_events.saturating_sub(1);
                    }
                    Work::Note(note)
                }
                InboxItem::EventsDropped => Work::EventsDropped,
            };
        }
        if std::mem::take(&mut inbox.refresh) {
            return Work::Refresh;
        }
        inbox = shared.ready.wait(inbox).unwrap_or_else(|e| e.into_inner());
    }
}

fn run_worker(client: Arc<ControlClient>, shared: Arc<Shared>, wake: Arc<dyn Fn() + Send + Sync>) {
    let mut worker = Worker::new(client, Arc::clone(&shared), wake);
    loop {
        match next_work(&shared) {
            Work::Stop => break,
            Work::Note(note) => worker.handle_note(note),
            Work::EventsDropped => worker.resync(),
            Work::Refresh => worker.refresh(),
        }
    }
}

/// Optional event-driven fleet status bridge over the local bus's `control.sock`
/// ([`fleet_client::ControlClient`] + [`agent_manager_core::Model`], one worker thread, zero
/// polling timers, zero subprocesses).
///
/// Degrades to a zero-thread, zero-overhead no-op when `control.sock` is unavailable or disabled
/// via `GLYPH_NO_FLEET=1` (or `GLYPH_STAGE_NO_FLEET=1`).
pub struct FleetBridge {
    enabled: bool,
    shared: Arc<Shared>,
    bus: Option<Arc<ControlClient>>,
    worker: Option<JoinHandle<()>>,
}

impl std::fmt::Debug for FleetBridge {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("FleetBridge")
            .field("enabled", &self.enabled)
            .field("has_worker", &self.worker.is_some())
            .finish()
    }
}

impl FleetBridge {
    /// Auto-discover `<bus_dir>/control.sock` and start the event-driven worker, or return
    /// [`Self::disabled`] (zero threads) if unavailable or opted out via `GLYPH_NO_FLEET`.
    #[must_use]
    pub fn start(wake: Arc<dyn Fn() + Send + Sync>) -> Self {
        match discover_control_socket() {
            Some(socket_path) => Self::start_with_socket(socket_path, wake),
            None => Self::disabled(),
        }
    }

    /// Start the event-driven bridge against an explicit `control.sock` path (for custom bus
    /// locations and hermetic tests).
    #[must_use]
    pub fn start_with_socket(socket_path: PathBuf, wake: Arc<dyn Fn() + Send + Sync>) -> Self {
        let shared = Arc::new(Shared::new(SharedState::default()));
        let sink_shared = Arc::clone(&shared);
        let sink: ControlSink = Arc::new(move |note| sink_shared.push_note(note));
        let client = match ControlClient::start_with_client_name(socket_path, CLIENT_NAME, sink) {
            Ok(client) => Arc::new(client),
            Err(err) => {
                log::warn!("glyph-host: fleet bridge disabled: control.sock client failed ({err})");
                return Self::disabled();
            }
        };
        let bg = Arc::clone(&shared);
        let worker_client = Arc::clone(&client);
        let worker = thread::Builder::new()
            .name("glyph-fleet-bridge".to_owned())
            .spawn(move || run_worker(worker_client, bg, wake))
            .map_err(|err| log::warn!("glyph-host: fleet bridge worker failed to start ({err})"))
            .ok();
        let enabled = worker.is_some();
        Self {
            enabled,
            shared,
            bus: enabled.then_some(client),
            worker,
        }
    }

    /// Create a zero-overhead disabled bridge (no thread, no socket).
    #[must_use]
    pub fn disabled() -> Self {
        Self {
            enabled: false,
            shared: Arc::new(Shared::new(SharedState::default())),
            bus: None,
            worker: None,
        }
    }

    /// Alias for [`Self::disabled`] (zero-overhead disabled bridge).
    #[must_use]
    pub fn start_disabled() -> Self {
        Self::disabled()
    }

    /// Create an enabled bridge backed by static agent data (no thread, no socket) for
    /// deterministic unit tests.
    #[must_use]
    pub fn from_static(agents: Vec<FleetAgent>) -> Self {
        Self::from_static_with_host(agents, None)
    }

    /// Create an enabled static bridge scoped to an explicit `local_host` (deterministic tests).
    #[must_use]
    pub fn from_static_with_host(agents: Vec<FleetAgent>, local_host: Option<String>) -> Self {
        Self {
            enabled: true,
            shared: Arc::new(Shared::new(SharedState {
                agents,
                local_host,
                ..SharedState::default()
            })),
            bus: None,
            worker: None,
        }
    }

    /// Whether this bridge is active (live worker or static test snapshot).
    #[must_use]
    pub const fn is_enabled(&self) -> bool {
        self.enabled
    }

    /// Local host name reported by the fleet bus `hello` (or its view), if known.
    #[must_use]
    pub fn local_host(&self) -> Option<String> {
        if !self.enabled {
            return None;
        }
        self.shared.state().local_host.clone()
    }

    /// The bus's `stream.sock` as its `hello` names it, while connected.
    #[must_use]
    pub fn stream_socket(&self) -> Option<PathBuf> {
        if !self.enabled {
            return None;
        }
        self.shared.state().stream_socket.clone()
    }

    /// Snapshot clone of the latest known live fleet agents.
    #[must_use]
    pub fn agents(&self) -> Vec<FleetAgent> {
        if !self.enabled {
            return Vec::new();
        }
        self.shared.state().agents.clone()
    }

    /// Snapshot clone of known live fleet agents while connected to `control.sock` (or backed by a
    /// static test fixture). Returns empty while a live worker is disconnected so palette entries
    /// never display stale agent statuses.
    #[must_use]
    pub fn live_agents(&self) -> Vec<FleetAgent> {
        if !self.enabled {
            return Vec::new();
        }
        let guard = self.shared.state();
        if self.worker.is_some() && !guard.connected {
            return Vec::new();
        }
        guard.agents.clone()
    }

    /// Ask the worker to read the agents slice afresh. No-op when disabled or static. A bus that
    /// is down reconnects on its own (the client watches the socket); nothing here retries.
    pub fn request_refresh(&self) {
        if !self.enabled || self.worker.is_none() {
            return;
        }
        self.shared.ask_refresh();
    }

    /// Resolve a titlebar status pill `(label, sRGB color)` for a local terminal window, if it
    /// matches a known fleet agent on the local host while connected (or in static test fixtures).
    /// Suppresses stale pills while a live bridge is disconnected from `control.sock`.
    #[must_use]
    pub fn badge_for_terminal(
        &self,
        termd_id: Option<&str>,
        title: &str,
    ) -> Option<(String, [f32; 4])> {
        if !self.enabled {
            return None;
        }
        let guard = self.shared.state();
        if self.worker.is_some() && !guard.connected {
            return None;
        }
        let agent = match_terminal_to_agent_scoped(
            &guard.agents,
            guard.local_host.as_deref(),
            termd_id,
            title,
        )?;
        Some(format_agent_badge(agent, title))
    }

    /// JSON response payload for `ControlCommand::QueryAdapter { name: "fleet" }`.
    #[must_use]
    pub fn query_json(&self) -> serde_json::Value {
        let state = self.shared.state().clone();
        serde_json::json!({
            "adapter": "fleet",
            "enabled": self.enabled,
            "connected": state.connected,
            "transport": "control.sock",
            "local_host": state.local_host,
            "count": state.agents.len(),
            "agents": state.agents,
            "last_error": state.last_error,
        })
    }
}

impl Drop for FleetBridge {
    fn drop(&mut self) {
        // Close the socket first so any blocked `write_line` fails immediately instead of stalling
        // teardown up to `WRITE_TIMEOUT`.
        if let Some(bus) = self.bus.take() {
            bus.close();
        }
        self.shared.stop();
        if let Some(handle) = self.worker.take() {
            let _ = handle.join();
        }
    }
}

#[cfg(test)]
mod tests {
    use std::cell::{Cell, RefCell};
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::time::{Duration, Instant};

    use agent_manager_core::{AgentRow, HostView};
    use agent_wire::{AgentChangeEvent, KindedEvent, StatusEvent, CONTROL_EV_BUS};
    use fleet_client::fake_bus::FakeBus;

    use super::*;

    fn sample_agent(name: &str, status: AgentStatus) -> FleetAgent {
        FleetAgent {
            name: name.to_owned(),
            host: "workstation".to_owned(),
            status,
            session: format!("agent-{name}"),
            backend: "agy".to_owned(),
        }
    }

    #[test]
    fn agent_status_parses_case_insensitively_and_maps_pills() {
        assert_eq!(AgentStatus::parse("Processing"), AgentStatus::Processing);
        assert_eq!(AgentStatus::parse(" WAITING "), AgentStatus::Waiting);
        assert_eq!(AgentStatus::parse("idle"), AgentStatus::Idle);
        assert_eq!(AgentStatus::parse("ENDED"), AgentStatus::Ended);
        assert_eq!(
            AgentStatus::parse("booting"),
            AgentStatus::Unknown("booting".to_owned())
        );

        assert_eq!(status_pill(&AgentStatus::Processing).0, "RUN");
        assert_eq!(status_pill(&AgentStatus::Waiting).0, "WAIT");
        assert_eq!(status_pill(&AgentStatus::Idle).0, "IDLE");
        assert_eq!(status_pill(&AgentStatus::Ended).0, "END");

        let (unk_label, unk_color) = status_pill(&AgentStatus::Unknown("bootstrapping".to_owned()));
        assert_eq!(unk_label, "BOOTST");
        assert_eq!(unk_color[3], 1.0);

        let (utf8_label, _) = status_pill(&AgentStatus::Unknown("🦀✨🚀🔥🎉🌟⚡".to_owned()));
        assert_eq!(utf8_label.chars().count(), 6);
        assert_eq!(status_pill(&AgentStatus::Unknown(String::new())).0, "UNK");

        let agent = sample_agent("builder", AgentStatus::Waiting);
        let json = serde_json::to_string(&agent).expect("serialize");
        let parsed: FleetAgent = serde_json::from_str(&json).expect("deserialize");
        assert_eq!(parsed, agent);
    }

    #[test]
    fn terminal_matching_and_badge_formatting_avoid_prefix_collisions() {
        let agents = vec![
            sample_agent("worker", AgentStatus::Idle),
            sample_agent("worker-2", AgentStatus::Waiting),
            FleetAgent {
                name: "reviewer".to_owned(),
                host: "host-a".to_owned(),
                status: AgentStatus::Processing,
                session: "custom-sess-99".to_owned(),
                backend: "claude".to_owned(),
            },
        ];

        let m = match_terminal_to_agent(&agents, Some("custom-sess-99"), "zsh").expect("session");
        assert_eq!(m.name, "reviewer");
        let m = match_terminal_to_agent(&agents, Some("agent-worker-2"), "shell").expect("prefix");
        assert_eq!(m.name, "worker-2");
        let m = match_terminal_to_agent(&agents, Some("worker"), "shell").expect("name");
        assert_eq!(m.name, "worker");

        assert!(match_terminal_to_agent(&agents, Some("stage-123-1"), "worker-2 — bash").is_none());
        assert!(match_terminal_to_agent(&agents, Some("stage-123-1"), "worker").is_none());

        let m = match_terminal_to_agent(&agents, None, "worker-2").expect("exact title");
        assert_eq!(m.name, "worker-2");
        assert!(match_terminal_to_agent(&agents, None, "worker-2 — bash").is_none());
        assert!(match_terminal_to_agent(&agents, None, "ssh worker").is_none());
        assert!(match_terminal_to_agent(&agents, Some("myworker"), "myworker — zsh").is_none());

        let bridge = FleetBridge::from_static(agents);
        assert!(bridge.is_enabled());
        let (compact, _) = bridge
            .badge_for_terminal(Some("agent-worker-2"), "worker-2 — zsh")
            .expect("compact badge");
        assert_eq!(compact, "WAIT");

        let (prefixed_collision, _) = bridge
            .badge_for_terminal(Some("agent-worker"), "worker-2")
            .expect("prefixed badge on substring collision");
        assert_eq!(prefixed_collision, "worker: IDLE");

        let (prefixed, _) = bridge
            .badge_for_terminal(Some("custom-sess-99"), "zsh")
            .expect("prefixed badge");
        assert_eq!(prefixed, "reviewer: RUN");

        // Cross-host same-name isolation: local terminal matches only `local_host` ("omega"),
        // never an alphabetically earlier remote host ("alpha").
        let cross_host = FleetBridge::from_static_with_host(
            vec![
                FleetAgent {
                    name: "lead".to_owned(),
                    host: "alpha".to_owned(),
                    status: AgentStatus::Waiting,
                    session: "agent-lead".to_owned(),
                    backend: "agy".to_owned(),
                },
                FleetAgent {
                    name: "lead".to_owned(),
                    host: "omega".to_owned(),
                    status: AgentStatus::Processing,
                    session: "agent-lead".to_owned(),
                    backend: "agy".to_owned(),
                },
                FleetAgent {
                    name: "only-remote".to_owned(),
                    host: "alpha".to_owned(),
                    status: AgentStatus::Waiting,
                    session: "agent-only-remote".to_owned(),
                    backend: "agy".to_owned(),
                },
            ],
            Some("omega".to_owned()),
        );
        let (local_badge, _) = cross_host
            .badge_for_terminal(Some("agent-lead"), "zsh")
            .expect("local lead badge");
        assert_eq!(local_badge, "lead: RUN");
        assert!(
            cross_host
                .badge_for_terminal(Some("agent-only-remote"), "zsh")
                .is_none(),
            "remote-only agent must never badge a local terminal"
        );

        // Long / control-char agent names are sanitized and capped.
        let noisy = FleetAgent {
            name: "agent\x1b[31m-very-long-name-exceeding-twenty-four-chars".to_owned(),
            host: "omega".to_owned(),
            status: AgentStatus::Idle,
            session: "s".to_owned(),
            backend: "agy".to_owned(),
        };
        let (clean_badge, _) = format_agent_badge(&noisy, "zsh");
        assert!(!clean_badge.chars().any(char::is_control));
        assert!(clean_badge.contains('…'), "{clean_badge}");

        let disabled = FleetBridge::start_disabled();
        assert!(!disabled.is_enabled());
        assert!(disabled.worker.is_none());
        assert!(disabled.agents().is_empty());
        assert!(disabled
            .badge_for_terminal(Some("agent-worker"), "worker")
            .is_none());
        let dj = disabled.query_json();
        assert_eq!(dj["adapter"], "fleet");
        assert_eq!(dj["enabled"], false);
        assert_eq!(dj["connected"], false);
        assert_eq!(dj["transport"], "control.sock");
        assert_eq!(dj["count"], 0);
    }

    struct TempDir {
        path: PathBuf,
    }

    impl TempDir {
        fn new(prefix: &str) -> Self {
            static COUNTER: AtomicUsize = AtomicUsize::new(0);
            let n = COUNTER.fetch_add(1, Ordering::Relaxed);
            let path = PathBuf::from(format!("/tmp/gfb-{prefix}-{}-{n}", std::process::id()));
            let _ = std::fs::remove_dir_all(&path);
            std::fs::create_dir_all(&path).expect("create temp test dir");
            Self { path }
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.path);
        }
    }

    #[test]
    fn socket_discovery_respects_no_fleet_explicit_agent_program_and_home_before_bind() {
        use std::os::unix::net::UnixListener;

        let tmp = TempDir::new("disc");
        let explicit_sock = tmp.path.join("explicit.sock");
        let _l1 = UnixListener::bind(&explicit_sock).expect("bind explicit");
        let agent_program = tmp.path.join("custom-bin/agent");
        let home_dir = tmp.path.join("home");
        let home_rmux = home_dir.join(".local/bin/.rmuxai");
        std::fs::create_dir_all(&home_rmux).expect("mkdir home .rmuxai");
        let reg_file = tmp.path.join("not-a-socket");
        std::fs::write(&reg_file, b"text").expect("write regular file");
        let disc = |no: Option<&str>, explicit: Option<&Path>, prog: Option<&Path>, home| {
            discover_control_socket_with(no, explicit.map(Path::as_os_str), prog, home)
        };

        // GLYPH_NO_FLEET=1 / true disables discovery outright.
        for no in ["1", "TRUE"] {
            assert_eq!(
                disc(
                    Some(no),
                    Some(&explicit_sock),
                    Some(&agent_program),
                    Some(&home_dir)
                ),
                None
            );
        }
        // An explicit socket wins over the agent program and HOME, even before bind.
        assert_eq!(
            disc(
                Some("0"),
                Some(&explicit_sock),
                Some(&agent_program),
                Some(&home_dir)
            ),
            Some(explicit_sock.clone())
        );
        let future_sock = tmp.path.join("future.sock");
        assert_eq!(
            disc(None, Some(&future_sock), None, Some(&home_dir)),
            Some(future_sock)
        );
        // An existing non-socket file is refused.
        assert_eq!(disc(None, Some(&reg_file), None, Some(&home_dir)), None);
        // Beside an absolute agent program (fleet-client's rule), even before bind.
        assert_eq!(
            disc(None, None, Some(&agent_program), Some(&home_dir)),
            Some(tmp.path.join("custom-bin/.rmuxai/bus/control.sock"))
        );
        // A bare (PATH-less) `agent` falls through to HOME/.local/bin/.rmuxai.
        assert_eq!(
            disc(None, None, Some(Path::new("agent")), Some(&home_dir)),
            Some(home_rmux.join("bus/control.sock"))
        );
        // A home without rmuxai installed: zero-thread no-op.
        assert_eq!(
            disc(None, None, None, Some(&tmp.path.join("empty-home"))),
            None
        );
    }

    // ── The worker over a scripted bus: the model's ordering, without a socket ──────────────

    /// Records what the worker sends; ids count from 1.
    #[derive(Default)]
    struct ScriptBus {
        sent: RefCell<Vec<(u64, ControlOp)>>,
        subscribed: RefCell<Vec<Vec<String>>>,
        next: Cell<u64>,
        down: Cell<bool>,
    }

    impl BusPort for ScriptBus {
        fn request(&self, op: ControlOp) -> Result<u64, String> {
            if self.down.get() {
                return Err("the local bus (control.sock) is not connected".to_owned());
            }
            let id = self.next.get() + 1;
            self.next.set(id);
            self.sent.borrow_mut().push((id, op));
            Ok(id)
        }

        fn subscribe(&self, hosts: Vec<String>) {
            self.subscribed.borrow_mut().push(hosts);
        }
    }

    impl ScriptBus {
        /// The `view` payloads sent so far, with their ids.
        fn views(&self) -> Vec<(u64, serde_json::Value)> {
            self.sent
                .borrow()
                .iter()
                .filter_map(|(id, op)| match op {
                    ControlOp::Rpc { rpc, payload, .. } if rpc == OP_VIEW => {
                        Some((*id, payload.clone().unwrap_or_default()))
                    }
                    _ => None,
                })
                .collect()
        }
    }

    fn row(name: &str, status: &str) -> AgentRow {
        AgentRow {
            name: name.to_owned(),
            backend: "agy".to_owned(),
            status: status.to_owned(),
            live: true,
            session: format!("agent-{name}"),
            session_id: format!("sess-{name}"),
            ..AgentRow::default()
        }
    }

    fn view(host: &str, inst: &str, host_ver: u64, agents: Vec<AgentRow>) -> View {
        View {
            host: host.to_owned(),
            hosts: vec![HostView {
                host: host.to_owned(),
                reachable: true,
                bus_instance: inst.to_owned(),
                host_ver,
                agents,
                ..HostView::default()
            }],
            ..View::default()
        }
    }

    fn event(inst: &str, host_ver: u64, event: KindedEvent) -> ControlNote {
        ControlNote::Event(Box::new(ControlEvent {
            ev: CONTROL_EV_BUS.to_owned(),
            bus_instance: inst.to_owned(),
            host_ver,
            event,
        }))
    }

    fn connected() -> KindedEvent {
        KindedEvent::Connected {
            at: agent_wire::Time::default(),
            reason: agent_wire::CONNECTED_START.to_owned(),
        }
    }

    fn status(host: &str, agent: &str, status: &str, hook: &str) -> KindedEvent {
        KindedEvent::Status(StatusEvent {
            host: host.to_owned(),
            agent: agent.to_owned(),
            status: status.to_owned(),
            event: hook.to_owned(),
            ..StatusEvent::default()
        })
    }

    fn reply(id: u64, answer: &View) -> ControlNote {
        let data = serde_json::value::to_raw_value(answer).expect("view json");
        ControlNote::Reply(ControlResponse {
            id,
            ok: true,
            data: Some(data),
            ..ControlResponse::default()
        })
    }

    fn hello(local_host: &str) -> ControlNote {
        ControlNote::Up(ControlHelloData {
            local_host: local_host.to_owned(),
            stream_socket: "/tmp/bus/stream.sock".to_owned(),
            ..ControlHelloData::default()
        })
    }

    fn scripted() -> (Worker<ScriptBus>, Arc<Shared>, Arc<AtomicUsize>) {
        let shared = Arc::new(Shared::new(SharedState::default()));
        let wakes = Arc::new(AtomicUsize::new(0));
        let w = Arc::clone(&wakes);
        let worker = Worker::new(
            ScriptBus::default(),
            Arc::clone(&shared),
            Arc::new(move || {
                w.fetch_add(1, Ordering::SeqCst);
            }),
        );
        (worker, shared, wakes)
    }

    fn statuses(shared: &Shared) -> Vec<(String, AgentStatus)> {
        shared
            .state()
            .agents
            .iter()
            .map(|a| (a.name.clone(), a.status.clone()))
            .collect()
    }

    /// `hello` subscribes; the bus's `connected` reads the agents slice of every host; the
    /// answer is projected and wakes the host.
    #[test]
    fn connected_reads_the_agents_slice_and_projects_live_agents() {
        let (mut w, shared, wakes) = scripted();
        w.handle_note(hello("node-1"));
        assert_eq!(*w.bus.subscribed.borrow(), vec![Vec::<String>::new()]);
        assert!(w.bus.views().is_empty(), "the read waits for `connected`");
        w.handle_note(event("i1", 1, connected()));
        let views = w.bus.views();
        assert_eq!(views.len(), 1);
        let payload = &views[0].1;
        assert_eq!(payload["only"], serde_json::json!(["agents"]));
        assert!(payload.get("hosts").is_none(), "{payload}");
        assert!(payload.get("local").is_none(), "{payload}");

        let mut gone = row("gone", "ended");
        gone.live = false;
        let before = wakes.load(Ordering::SeqCst);
        w.handle_note(reply(
            views[0].0,
            &view("node-1", "i1", 1, vec![row("builder", "processing"), gone]),
        ));
        assert_eq!(
            statuses(&shared),
            vec![("builder".to_owned(), AgentStatus::Processing)]
        );
        assert!(wakes.load(Ordering::SeqCst) > before);
        let st = shared.state().clone();
        assert!(st.connected);
        assert_eq!(st.local_host.as_deref(), Some("node-1"));
        assert_eq!(
            st.stream_socket.as_deref(),
            Some(Path::new("/tmp/bus/stream.sock"))
        );
        assert_eq!(st.agents[0].session, "agent-builder");
        assert_eq!(st.agents[0].host, "node-1");
    }

    /// Answers can land out of order: a host read started after a whole read answers first, and
    /// the older whole read landing after it does not replace the newer agents slice.
    #[test]
    fn an_older_view_answer_landing_after_a_newer_one_does_not_clobber_it() {
        let (mut w, shared, _) = scripted();
        w.handle_note(hello("node-1"));
        w.handle_note(event("i1", 1, connected()));
        let first = w.bus.views()[0].0;
        w.handle_note(reply(
            first,
            &view("node-1", "i1", 1, vec![row("builder", "processing")]),
        ));

        // A turn ends (`Stop` reads that host again) ...
        w.handle_note(event("i1", 3, status("node-1", "builder", "idle", "Stop")));
        let host_read = w.bus.views()[1].clone();
        assert_eq!(host_read.1["hosts"], serde_json::json!(["node-1"]));
        assert_eq!(
            statuses(&shared),
            vec![("builder".to_owned(), AgentStatus::Idle)],
            "a status event applies in place at once"
        );
        // ... then a person's refresh reads every host.
        w.refresh();
        let whole = w.bus.views()[2].0;
        // The whole read (newer) answers first: builder went on to work.
        w.handle_note(reply(
            whole,
            &view("node-1", "i1", 5, vec![row("builder", "processing")]),
        ));
        assert_eq!(
            statuses(&shared),
            vec![("builder".to_owned(), AgentStatus::Processing)]
        );
        // The host read (older, stamped before it) lands last and changes nothing.
        w.handle_note(reply(
            host_read.0,
            &view("node-1", "i1", 3, vec![row("builder", "idle")]),
        ));
        assert_eq!(
            statuses(&shared),
            vec![("builder".to_owned(), AgentStatus::Processing)],
            "the older answer must not replace the newer one"
        );
    }

    /// A slice that changed while a whole read ran is read again once that read lands, so the
    /// whole read's older rows never stay.
    #[test]
    fn an_event_during_a_whole_read_reads_that_host_again_after_it() {
        let (mut w, shared, _) = scripted();
        w.handle_note(hello("node-1"));
        w.handle_note(event("i1", 1, connected()));
        let first = w.bus.views()[0].0;
        w.handle_note(reply(
            first,
            &view("node-1", "i1", 1, vec![row("builder", "processing")]),
        ));
        w.refresh();
        let whole = w.bus.views()[1].0;
        w.handle_note(event("i1", 3, status("node-1", "builder", "idle", "Stop")));
        assert_eq!(
            w.bus.views().len(),
            2,
            "the host read waits for the whole one"
        );
        w.handle_note(reply(
            whole,
            &view("node-1", "i1", 2, vec![row("builder", "processing")]),
        ));
        let views = w.bus.views();
        assert_eq!(views.len(), 3, "the changed host is read again");
        assert_eq!(views[2].1["hosts"], serde_json::json!(["node-1"]));
        w.handle_note(reply(
            views[2].0,
            &view("node-1", "i1", 3, vec![row("builder", "idle")]),
        ));
        assert_eq!(
            statuses(&shared),
            vec![("builder".to_owned(), AgentStatus::Idle)]
        );
    }

    /// Down keeps the last agents, reports why, and a failed read leaves nothing waiting;
    /// the next `hello` subscribes again.
    #[test]
    fn down_reports_why_and_a_failed_read_leaves_nothing_in_flight() {
        let (mut w, shared, _) = scripted();
        w.handle_note(hello("node-1"));
        w.handle_note(event("i1", 1, connected()));
        let first = w.bus.views()[0].0;
        w.handle_note(reply(
            first,
            &view("node-1", "i1", 1, vec![row("builder", "idle")]),
        ));
        w.bus.down.set(true);
        w.handle_note(ControlNote::Down("control.sock closed".to_owned()));
        let st = shared.state().clone();
        assert!(!st.connected);
        assert_eq!(st.last_error.as_deref(), Some("control.sock closed"));
        assert_eq!(st.agents.len(), 1, "the last agents stay while down");
        w.refresh();
        assert!(w.pending.is_empty() && w.deferred.is_empty());
        w.bus.down.set(false);
        w.handle_note(hello("node-1"));
        assert_eq!(w.bus.subscribed.borrow().len(), 2);
        assert!(shared.state().connected);
        // The failed read's error shows until the reconnect's own read lands.
        assert!(shared.state().last_error.is_some());
        w.handle_note(event("i2", 1, connected()));
        let again = w.bus.views().last().expect("the reconnect's read").0;
        w.handle_note(reply(
            again,
            &view("node-1", "i2", 1, vec![row("builder", "idle")]),
        ));
        assert_eq!(shared.state().last_error, None);
    }

    /// Events past the bound are stripped and replaced with one `EventsDropped` marker appended
    /// AFTER existing non-event notes, preserving strict FIFO order relative to `Up`/`Down`/`Reply`.
    #[test]
    fn queued_events_are_bounded_and_preserve_fifo_behind_up_down() {
        let shared = Shared::new(SharedState::default());
        {
            let mut inbox = shared.inbox();
            queue_note(&mut inbox, ControlNote::Down("x".to_owned()));
            for v in 0..MAX_QUEUED_EVENTS as u64 {
                queue_note(&mut inbox, event("i1", v + 1, connected()));
            }
            assert_eq!(inbox.queued_events, MAX_QUEUED_EVENTS);
            queue_note(&mut inbox, event("i1", 9999, connected()));
            assert_eq!(inbox.queued_events, 0);
            assert_eq!(inbox.notes.len(), 2, "Down kept ahead of EventsDropped");
        }
        // `Down` must be dequeued strictly BEFORE `EventsDropped`.
        assert!(matches!(
            next_work(&shared),
            Work::Note(ControlNote::Down(_))
        ));
        assert!(matches!(next_work(&shared), Work::EventsDropped));
    }

    #[test]
    fn unreachable_peer_agents_are_omitted_and_closing_reason_surfaces_in_last_error() {
        let shared = Arc::new(Shared::new(SharedState::default()));
        let mut w = Worker::new(ScriptBus::default(), Arc::clone(&shared), Arc::new(|| {}));
        w.handle_note(ControlNote::Up(ControlHelloData {
            local_host: "node-1".to_owned(),
            bus_instance: "i1".to_owned(),
            host_ver: 1,
            ..ControlHelloData::default()
        }));
        w.handle_note(event("i1", 1, connected()));
        let req_id = w.bus.views().last().expect("read").0;
        let mixed = View {
            host: "node-1".to_owned(),
            hosts: vec![
                HostView {
                    host: "node-1".to_owned(),
                    // Local host stays visible even if a transient read marked reachable=false.
                    reachable: false,
                    agents: vec![row("local-a", "idle")],
                    ..HostView::default()
                },
                HostView {
                    host: "peer-live".to_owned(),
                    reachable: true,
                    agents: vec![row("live-remote", "idle")],
                    ..HostView::default()
                },
                HostView {
                    host: "peer-dead".to_owned(),
                    reachable: false,
                    agents: vec![row("stale-remote", "processing")],
                    ..HostView::default()
                },
            ],
            ..View::default()
        };
        w.handle_note(reply(req_id, &mixed));
        let names: Vec<_> = shared
            .state()
            .agents
            .iter()
            .map(|a| a.name.clone())
            .collect();
        assert_eq!(names, vec!["local-a", "live-remote"]);

        // Closing reason is preferred over generic "control.sock closed" on the following Down.
        w.handle_note(ControlNote::Closing(agent_wire::ControlClosingEvent {
            ev: "closing".to_owned(),
            reason: "too_many_connections".to_owned(),
            message: "cap 64 reached".to_owned(),
            limit_bytes: 0,
        }));
        w.handle_note(ControlNote::Down("control.sock closed".to_owned()));
        assert_eq!(
            shared.state().last_error.as_deref(),
            Some("control.sock closing (too_many_connections): cap 64 reached")
        );
    }

    // ── End to end over fleet-client's FakeBus ──────────────────────────────────────────────

    /// Counts wakes so a test can wait on the bridge (a condvar with a ceiling, never a sleep).
    #[derive(Default)]
    struct Wakes {
        n: Mutex<u64>,
        cv: Condvar,
    }

    impl Wakes {
        fn callback(self: &Arc<Self>) -> Arc<dyn Fn() + Send + Sync> {
            let me = Arc::clone(self);
            Arc::new(move || {
                *me.n.lock().expect("wakes") += 1;
                me.cv.notify_all();
            })
        }

        fn wait_for(&self, what: &str, mut pred: impl FnMut() -> bool) {
            let deadline = Instant::now() + Duration::from_secs(10);
            let mut n = self.n.lock().expect("wakes");
            while !pred() {
                let left = deadline.saturating_duration_since(Instant::now());
                assert!(!left.is_zero(), "timed out waiting for {what}");
                n = self.cv.wait_timeout(n, left).expect("wakes").0;
            }
        }
    }

    fn fake_view(agents: Vec<AgentRow>) -> View {
        View {
            host: "node-1".to_owned(),
            hosts: vec![HostView {
                host: "node-1".to_owned(),
                reachable: true,
                agents,
                ..HostView::default()
            }],
            ..View::default()
        }
    }

    fn status_of(bridge: &FleetBridge, name: &str) -> Option<AgentStatus> {
        bridge
            .agents()
            .into_iter()
            .find(|a| a.name == name)
            .map(|a| a.status)
    }

    #[test]
    fn fake_bus_connects_reads_view_and_applies_live_events() {
        let bus = FakeBus::start("node-1");
        bus.set_view(fake_view(vec![row("builder", "processing")]));
        let wakes = Arc::new(Wakes::default());
        let bridge = FleetBridge::start_with_socket(bus.control_path(), wakes.callback());
        assert!(bridge.is_enabled());
        wakes.wait_for("the first view", || bridge.agents().len() == 1);
        assert_eq!(bridge.local_host().as_deref(), Some("node-1"));
        assert_eq!(bridge.stream_socket(), Some(bus.stream_path()));
        let q = bridge.query_json();
        assert_eq!(q["connected"], true);
        assert_eq!(q["transport"], "control.sock");
        assert_eq!(q["count"], 1);
        assert_eq!(q["agents"][0]["name"], "builder");
        assert_eq!(q["agents"][0]["status"], "processing");
        let reads = bus.requests_of(OP_VIEW);
        assert_eq!(reads[0].payload["only"], serde_json::json!(["agents"]));
        assert_eq!(bus.subscriber_count(), 1);

        // An in-place status event updates the pill without a read.
        bus.push_event(status("node-1", "builder", "processing", "PostToolUse"));
        bus.edit_view(|v| v.hosts[0].agents[0].status = "waiting".to_owned());
        bus.push_event(status("node-1", "builder", "waiting", "PermissionRequest"));
        wakes.wait_for("waiting", || {
            status_of(&bridge, "builder") == Some(AgentStatus::Waiting)
        });
        assert_eq!(
            bridge.badge_for_terminal(Some("agent-builder"), "zsh"),
            Some(format_agent_badge(&bridge.agents()[0], "zsh"))
        );

        // A spawned agent is read in.
        bus.edit_view(|v| v.hosts[0].agents.push(row("helper", "idle")));
        bus.push_event(KindedEvent::Agent(AgentChangeEvent {
            host: "node-1".to_owned(),
            agent: "helper".to_owned(),
            change: "spawned".to_owned(),
            ..AgentChangeEvent::default()
        }));
        wakes.wait_for("the spawned agent", || {
            status_of(&bridge, "helper") == Some(AgentStatus::Idle)
        });
    }

    #[test]
    fn fake_bus_drop_and_return_resubscribes_and_reads_afresh() {
        let mut bus = FakeBus::start("node-1");
        bus.set_view(fake_view(vec![row("builder", "idle")]));
        let wakes = Arc::new(Wakes::default());
        let bridge = FleetBridge::start_with_socket(bus.control_path(), wakes.callback());
        wakes.wait_for("the first view", || bridge.agents().len() == 1);
        let reads = bus.requests_of(OP_VIEW).len();

        bus.go_down();
        wakes.wait_for("down", || {
            !bridge.query_json()["connected"].as_bool().unwrap_or(true)
        });
        assert!(bridge.query_json()["last_error"].is_string());
        assert_eq!(bridge.agents().len(), 1, "the last agents stay while down");
        assert!(
            bridge.live_agents().is_empty(),
            "live_agents() suppresses stale palette entries while disconnected"
        );
        assert_eq!(
            bridge.badge_for_terminal(Some("agent-builder"), "zsh"),
            None,
            "live badges are suppressed while disconnected so pills never go stale"
        );

        bus.edit_view(|v| v.hosts[0].agents.push(row("helper", "processing")));
        bus.come_up();
        wakes.wait_for("the new bus's view", || bridge.agents().len() == 2);
        assert_eq!(bridge.live_agents().len(), 2);
        assert!(bridge.query_json()["connected"].as_bool().unwrap_or(false));
        assert_eq!(bridge.query_json()["last_error"], serde_json::Value::Null);
        assert!(bus.hellos() >= 2);
        assert_eq!(bus.subscriber_count(), 1);
        assert!(bus.requests_of(OP_VIEW).len() > reads);

        // A caller's refresh reads again.
        let before = bus.requests_of(OP_VIEW).len();
        bridge.request_refresh();
        bus.wait_requests("a refresh read", |r| {
            r.iter().filter(|x| x.rpc == OP_VIEW).count() > before
        });
        drop(bridge);
        bus.wait_subscribers(0);
    }
}
