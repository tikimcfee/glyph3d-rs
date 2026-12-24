//! [`Fleet`]: one [`agent_manager_core::Model`] driven from the local bus over [`ControlClient`].
//!
//! - One worker thread is the model's single writer. It blocks on a condvar until the client
//!   reports a note or a caller asks for something: no timers, no polling.
//! - Bus events queued past [`MAX_QUEUED_EVENTS`] are dropped and the wanted slices are read
//!   afresh, as on a new subscription.
//! - At most [`MAX_RPC_IN_FLIGHT`] `rpc`s are out on the connection; the rest wait, in order.
//!   The model's reads, its actions and callers' own `rpc`s share that one path.
//! - After each batch of work that changed what readers see, the worker publishes an immutable
//!   [`Snapshot`] and calls `wake`; a batch that changed nothing costs no wake.
//! - Paused ([`Fleet::set_paused`]), the fleet unsubscribes, drops events where they arrive and
//!   reads nothing; unpausing subscribes again, and the bus's `connected` reads afresh once.
//! - The client reconnects on its own (socket watcher); every `Up` resubscribes and the bus's
//!   `connected` event reads the wanted slices again.

use std::collections::{HashMap, VecDeque};
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex, MutexGuard};
use std::thread::{self, JoinHandle};

use agent_manager_core::commands::{ActionRpc, Output};
use agent_manager_core::follow::{BusLine, Ended, HostRead, ItemRead, ViewRead};
use agent_manager_core::state::{Effect, Job};
use agent_manager_core::{Model, Slice, TaskReply, View};
use agent_wire::{
    CleanupRequest, ControlEvent, ControlHelloData, ControlOp, ControlResponse, KindedEvent,
    ManageRequest, ManageTrackRequest, ManageUntrackRequest, ManageViewRequest, ReadFileRequest,
    ReadFileResponse, RespondRequest, ResumeRequest, ReviveRequest, SpawnRequest, SpawnResponse,
    TranscriptRequest, OP_CLEANUP, OP_MANAGE_TRACK, OP_MANAGE_UNTRACK, OP_READ_FILE, OP_RESPOND,
    OP_RESUME, OP_REVIVE, OP_SEND, OP_SPAWN, OP_TRANSCRIPT, OP_VIEW,
};

use crate::control::{ControlClient, ControlNote, ControlSink};
use crate::transcript::RespondKind;

/// Default byte cap for [`Fleet::request_transcript`] tail fetches (`192 KiB`).
pub const DEFAULT_TRANSCRIPT_MAX_BYTES: usize = 192 * 1024;

/// Most `rpc`s in flight on the connection at once (the bus refuses the 17th concurrent one on a
/// connection).
pub const MAX_RPC_IN_FLIGHT: usize = 12;

/// Bus events queued before the worker counts as too far behind to catch up one by one.
pub const MAX_QUEUED_EVENTS: usize = 2048;

/// Called after every published change, from the worker thread.
pub type Wake = Arc<dyn Fn() + Send + Sync>;

/// What a caller's [`Fleet::rpc`] got back: the bus's `data`, or why it failed.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Reply {
    pub ticket: u64,
    pub result: Result<String, String>,
}

/// A peer host the bus links to, with the terminal groups it serves.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct LinkedHost {
    pub host: String,
    pub reachable: bool,
    pub groups: Vec<String>,
}

/// The model as the worker last published it. Readers never change it.
#[derive(Clone, Debug, Default)]
pub struct Snapshot {
    /// Raised by every publish.
    pub version: u64,
    pub connected: bool,
    /// The bus's own host, from `hello` (or its view).
    pub local_host: Option<String>,
    /// The bus's `stream.sock` as its last `hello` named it; kept while the bus is down, so a
    /// reader lets go of what it watched there through the same path.
    pub stream_socket: Option<PathBuf>,
    /// The bus's optional `data.sock` as its last `hello` named it (`None` when omitted by the
    /// bus); kept while the bus is down and refreshed on reconnect.
    pub data_socket: Option<PathBuf>,
    /// Why the bus is down, or why the last read failed.
    pub last_error: Option<String>,
    /// `(host, agent)` named by bus events (status, agent, session, message) since the previous
    /// snapshot, so a reader can refresh what a row doesn't show, such as a transcript.
    pub touched: Vec<(String, String)>,
    pub model: Model,
}

impl Snapshot {
    /// Peer hosts in the view, in its order, each with the groups it serves while reachable.
    #[must_use]
    pub fn linked_hosts(&self) -> Vec<LinkedHost> {
        let local = self.local_host.as_deref();
        self.model
            .view
            .hosts
            .iter()
            .filter(|h| Some(h.host.as_str()) != local)
            .map(|h| LinkedHost {
                host: h.host.clone(),
                reachable: h.reachable,
                groups: if h.reachable {
                    h.termd_namespaces.clone()
                } else {
                    Vec::new()
                },
            })
            .collect()
    }
}

enum Item {
    Note(ControlNote),
    EventsDropped,
    Act(Box<dyn FnOnce(&mut Model) -> Effect + Send>),
    Pause(bool),
    Rpc {
        ticket: u64,
        target: String,
        op: String,
        payload: serde_json::Value,
    },
}

#[derive(Default)]
struct Inbox {
    items: VecDeque<Item>,
    /// `ControlNote::Event`s in `items` (bounded by [`MAX_QUEUED_EVENTS`]).
    queued_events: usize,
    refresh: bool,
    stopped: bool,
    /// Events are dropped where they arrive, with no wake.
    paused: bool,
}

/// Queues a client note. Events past [`MAX_QUEUED_EVENTS`] are all stripped and replaced with a
/// single [`Item::EventsDropped`] at the back, keeping FIFO order with everything else.
/// Returns whether the worker has something new to do.
fn queue_note(inbox: &mut Inbox, note: ControlNote) -> bool {
    if !matches!(note, ControlNote::Event(_)) {
        inbox.items.push_back(Item::Note(note));
        return true;
    }
    if inbox.paused {
        return false;
    }
    if inbox.queued_events >= MAX_QUEUED_EVENTS {
        inbox
            .items
            .retain(|n| !matches!(n, Item::Note(ControlNote::Event(_))));
        inbox.queued_events = 0;
        if !matches!(inbox.items.back(), Some(Item::EventsDropped)) {
            inbox.items.push_back(Item::EventsDropped);
        }
        return true;
    }
    inbox.queued_events += 1;
    inbox.items.push_back(Item::Note(note));
    true
}

struct Shared {
    snapshot: Mutex<Arc<Snapshot>>,
    replies: Mutex<Vec<Reply>>,
    inbox: Mutex<Inbox>,
    ready: Condvar,
}

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

impl Shared {
    fn new() -> Self {
        Self {
            snapshot: Mutex::new(Arc::new(Snapshot::default())),
            replies: Mutex::new(Vec::new()),
            inbox: Mutex::new(Inbox::default()),
            ready: Condvar::new(),
        }
    }

    fn push(&self, f: impl FnOnce(&mut Inbox)) {
        f(&mut lock(&self.inbox));
        self.ready.notify_one();
    }
}

/// What the worker needs of the bus: [`ControlClient`] in production, a scripted stand-in in
/// tests that drive the model's ordering without a socket.
pub(crate) trait BusPort {
    fn request(&self, op: ControlOp) -> Result<u64, String>;
    fn subscribe(&self, hosts: Vec<String>);
    fn unsubscribe(&self);
    fn data_socket(&self) -> Option<PathBuf> {
        None
    }
}

impl BusPort for Arc<ControlClient> {
    fn request(&self, op: ControlOp) -> Result<u64, String> {
        ControlClient::request(self, op)
    }

    fn subscribe(&self, hosts: Vec<String>) {
        // `false` means already subscribed (or down: the next connection replays it).
        let _ = ControlClient::subscribe(self, hosts);
    }

    fn unsubscribe(&self) {
        ControlClient::unsubscribe(self);
    }

    fn data_socket(&self) -> Option<PathBuf> {
        ControlClient::data_socket(self)
    }
}

/// An `rpc` in flight.
enum Pending {
    Full(ViewRead),
    Host(HostRead),
    Item(ItemRead),
    Job(Job, std::time::Instant),
    Caller(u64),
}

/// `rpc view` for `slices` of `hosts` (empty: every host the bus follows).
fn view_op(slices: &[Slice], fresh: bool, hosts: Vec<String>) -> ControlOp {
    let req = ManageViewRequest {
        manage: ManageRequest {
            only: slices.to_vec(),
            fresh,
            ..ManageRequest::default()
        },
        hosts,
        local: false,
    };
    ControlOp::Rpc {
        target: String::new(),
        rpc: OP_VIEW.to_owned(),
        payload: serde_json::to_value(req).ok(),
    }
}

/// The model's single writer.
pub(crate) struct Worker<B: BusPort> {
    bus: B,
    model: Model,
    pending: HashMap<u64, Pending>,
    deferred: VecDeque<(ControlOp, Pending)>,
    hello: Option<ControlHelloData>,
    /// The `stream.sock` the last `hello` named, kept while the bus is down.
    stream_socket: Option<PathBuf>,
    /// The optional `data.sock` the last `hello` named, kept while the bus is down.
    data_socket: Option<PathBuf>,
    down_reason: Option<String>,
    closing_reason: Option<String>,
    paused: bool,
    /// Agents named by events since the last publish.
    touched: Vec<(String, String)>,
    /// Something readers see changed outside the view (an action, an item, a reply).
    dirty: bool,
    shared: Arc<Shared>,
}

impl<B: BusPort> Worker<B> {
    fn new(bus: B, slices: &[Slice], shared: Arc<Shared>) -> Self {
        let mut model = Model::with_slices(slices.iter().copied());
        // Follow from the start; the first read comes with the subscription's `connected` event.
        let _ = model.start_follow();
        Self {
            bus,
            model,
            pending: HashMap::new(),
            deferred: VecDeque::new(),
            hello: None,
            stream_socket: None,
            data_socket: None,
            down_reason: None,
            closing_reason: None,
            paused: false,
            touched: Vec::new(),
            dirty: false,
            shared,
        }
    }

    fn handle(&mut self, item: Item) {
        match item {
            Item::Note(note) => self.handle_note(note),
            Item::EventsDropped if self.paused => {}
            Item::EventsDropped => {
                log::warn!(
                    "fleet-client: too many bus events queued; dropped them, reading afresh"
                );
                let eff = self.model.on_bus(&BusLine::Connected);
                self.dispatch(eff);
            }
            Item::Act(f) => {
                self.dirty = true;
                let eff = f(&mut self.model);
                self.dispatch(eff);
            }
            Item::Pause(paused) if paused == self.paused => {}
            Item::Pause(true) => {
                self.paused = true;
                self.model.stop_follow();
                self.bus.unsubscribe();
            }
            Item::Pause(false) => {
                self.paused = false;
                // The bus answers the subscription with `connected`, which reads once.
                let _ = self.model.start_follow();
                self.bus.subscribe(self.model.follow_hosts());
            }
            Item::Rpc {
                ticket,
                target,
                op,
                payload,
            } => {
                let target = match self.local_host() {
                    Some(local) if local == target => String::new(),
                    _ => target,
                };
                let op = ControlOp::Rpc {
                    target,
                    rpc: op,
                    payload: Some(payload),
                };
                self.request(op, Pending::Caller(ticket));
            }
        }
    }

    fn handle_note(&mut self, note: ControlNote) {
        match note {
            ControlNote::Up(hello) => {
                self.model.bus_started();
                if !hello.stream_socket.is_empty() {
                    self.stream_socket = Some(PathBuf::from(&hello.stream_socket));
                }
                self.data_socket = self.bus.data_socket();
                self.hello = Some(hello);
                self.down_reason = None;
                self.closing_reason = None;
                // The bus answers each subscription with a `connected` event, which reads.
                if !self.paused {
                    self.bus.subscribe(self.model.follow_hosts());
                }
            }
            ControlNote::Down(reason) => {
                let was_up = self.hello.take().is_some();
                let why = self.closing_reason.take().unwrap_or(reason);
                let _ = self.model.bus_ended(&Ended {
                    why: why.clone(),
                    connected: was_up,
                });
                self.down_reason = Some(why);
            }
            ControlNote::Reply(resp) => self.handle_reply(resp),
            ControlNote::Event(ev) => self.on_event(&ev),
            ControlNote::Closing(c) => {
                let msg = if c.message.is_empty() {
                    format!("control.sock closing ({})", c.reason)
                } else {
                    format!("control.sock closing ({}): {}", c.reason, c.message)
                };
                log::warn!("fleet-client: {msg}");
                self.closing_reason = Some(msg);
            }
        }
    }

    fn on_event(&mut self, ev: &ControlEvent) {
        if self.paused {
            return;
        }
        self.touched.extend(event_agents(&ev.event));
        let Some(line) = BusLine::from_kinded(&ev.event) else {
            return;
        };
        let eff = self.model.on_bus_at(&line, &ev.bus_instance, ev.host_ver);
        self.dispatch(eff);
    }

    /// A caller's refresh: the wanted slices from the bus's cached view (`fresh: false`).
    fn refresh(&mut self) {
        if self.paused {
            return;
        }
        let slices = self.model.wanted_slices_vec();
        self.dispatch(Effect::Refresh {
            slices,
            fresh: false,
        });
    }

    fn dispatch(&mut self, eff: Effect) {
        match eff {
            Effect::None => {}
            Effect::Run(job) => {
                match job
                    .command
                    .action()
                    .map(agent_manager_core::commands::Action::to_rpc)
                {
                    Some(Ok(rpc)) => {
                        let op = ActionRpc::to_control_op(&rpc);
                        self.request(op, Pending::Job(job, std::time::Instant::now()));
                    }
                    Some(Err(e)) => self.finish_job(job, Err(e.to_string()), 0),
                    None => self.finish_job(job, Err("no bus rpc for this command".into()), 0),
                }
            }
            Effect::Refresh { slices, fresh } => {
                if let Some(read) = self.model.begin_refresh_with(&slices, fresh) {
                    let op = view_op(&read.slices, read.fresh, Vec::new());
                    self.request(op, Pending::Full(read));
                }
            }
            Effect::ReadHosts(reads) => {
                for read in reads {
                    let op = view_op(&read.slices, read.fresh, vec![read.host.clone()]);
                    self.request(op, Pending::Host(read));
                }
            }
            Effect::ReadItems(reads) => {
                for read in reads {
                    let op = read.to_rpc().to_control_op();
                    self.request(op, Pending::Item(read));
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

    /// Sends one `rpc` (or queues it while [`MAX_RPC_IN_FLIGHT`] are out); an immediate failure
    /// (bus down) completes it with that failure.
    fn request(&mut self, op: ControlOp, pending: Pending) {
        // Behind anything already waiting, so the queue keeps its order.
        if self.pending.len() >= MAX_RPC_IN_FLIGHT || !self.deferred.is_empty() {
            self.deferred.push_back((op, pending));
            return;
        }
        self.send(op, pending);
    }

    fn send(&mut self, op: ControlOp, pending: Pending) {
        match self.bus.request(op) {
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
        let result = match (resp.ok, resp.data) {
            (true, Some(raw)) => Ok(raw.get().to_owned()),
            (true, None) => Ok(String::new()),
            (false, _) => Err(resp.error),
        };
        self.complete(pending, result);
        while self.pending.len() < MAX_RPC_IN_FLIGHT {
            let Some((op, pending)) = self.deferred.pop_front() else {
                break;
            };
            self.send(op, pending);
        }
    }

    fn complete(&mut self, pending: Pending, result: Result<String, String>) {
        let now = jiff::Timestamp::now();
        let eff = match pending {
            Pending::Full(read) => self.model.full_read_done(&read, parse_view(result), now),
            Pending::Host(read) => self.model.host_read_done(&read, parse_view(result), now),
            Pending::Item(read) => {
                self.dirty = true;
                let answer = result.and_then(|raw| {
                    let reply: TaskReply = serde_json::from_str(&raw)
                        .map_err(|e| format!("the bus's task answer didn't parse: {e}"))?;
                    read.answer(reply)
                });
                self.model.item_read_done(&read, answer, now)
            }
            Pending::Job(job, started) => {
                let ms = started.elapsed().as_millis();
                return self.finish_job(job, result, ms);
            }
            Pending::Caller(ticket) => {
                self.dirty = true;
                lock(&self.shared.replies).push(Reply { ticket, result });
                return;
            }
        };
        self.dispatch(eff);
    }

    fn finish_job(&mut self, job: Job, result: Result<String, String>, elapsed_ms: u128) {
        self.dirty = true;
        let (code, stdout, error) = match result {
            Ok(out) => (Some(0), out, String::new()),
            Err(e) => (None, String::new(), e),
        };
        let out = Output {
            command: job.command.clone(),
            code,
            stdout,
            stderr: String::new(),
            elapsed_ms,
            error,
        };
        let eff = self.model.finished(job, out);
        self.dispatch(eff);
    }

    fn local_host(&self) -> Option<&str> {
        self.hello
            .as_ref()
            .map(|h| h.local_host.as_str())
            .filter(|h| !h.is_empty())
            .or_else(|| Some(self.model.view.host.as_str()).filter(|h| !h.is_empty()))
    }

    /// Publishes the model for readers when anything they see changed; returns whether it did.
    fn publish(&mut self) -> bool {
        let hello = self.hello.as_ref();
        let connected = hello.is_some();
        let local_host = self.local_host().map(str::to_owned);
        let last_error = self
            .down_reason
            .clone()
            .or_else(|| self.model.load_error.clone());
        let stream_socket = self.stream_socket.clone();
        let data_socket = self.data_socket.clone();
        let mut current = lock(&self.shared.snapshot);
        let same = !std::mem::take(&mut self.dirty)
            && self.touched.is_empty()
            && current.connected == connected
            && current.local_host == local_host
            && current.stream_socket == stream_socket
            && current.data_socket == data_socket
            && current.last_error == last_error
            && current.model.view == self.model.view;
        if same {
            return false;
        }
        *current = Arc::new(Snapshot {
            version: current.version + 1,
            connected,
            local_host,
            stream_socket,
            data_socket,
            last_error,
            touched: std::mem::take(&mut self.touched),
            model: self.model.clone(),
        });
        true
    }
}

/// `(host, agent)` pairs an event names.
fn event_agents(ev: &KindedEvent) -> Vec<(String, String)> {
    let pair = |host: &str, agent: &str| (host.to_owned(), agent.to_owned());
    match ev {
        KindedEvent::Status(e) => vec![pair(&e.host, &e.agent)],
        KindedEvent::Agent(e) => vec![pair(&e.host, &e.agent)],
        KindedEvent::Session(e) if !e.agent.is_empty() => vec![pair(&e.host, &e.agent)],
        KindedEvent::Message(m) => [&m.to, &m.from]
            .into_iter()
            .filter_map(|who| who.split_once('@'))
            .map(|(agent, host)| pair(host, agent))
            .collect(),
        _ => Vec::new(),
    }
}

fn parse_view(result: Result<String, String>) -> Result<View, String> {
    let raw = result?;
    if raw.is_empty() {
        return Err("the bus answered `view` without data".to_owned());
    }
    serde_json::from_str::<View>(&raw)
        .map_err(|e| format!("the bus's `view` answer didn't parse: {e}"))
}

enum Work {
    Stop,
    Item(Item),
    Refresh,
    Idle,
}

/// The next piece of work, or `Idle` when the inbox is empty (blocking only when `block`).
fn next_work(shared: &Shared, block: bool) -> Work {
    let mut inbox = lock(&shared.inbox);
    loop {
        if inbox.stopped {
            return Work::Stop;
        }
        if let Some(item) = inbox.items.pop_front() {
            if matches!(item, Item::Note(ControlNote::Event(_))) {
                inbox.queued_events = inbox.queued_events.saturating_sub(1);
            }
            return Work::Item(item);
        }
        if std::mem::take(&mut inbox.refresh) {
            return Work::Refresh;
        }
        if !block {
            return Work::Idle;
        }
        inbox = shared.ready.wait(inbox).unwrap_or_else(|e| e.into_inner());
    }
}

/// Works until stopped, publishing and waking once per drained batch.
fn run_worker<B: BusPort>(mut worker: Worker<B>, wake: &Wake) {
    let shared = Arc::clone(&worker.shared);
    let mut block = true;
    loop {
        match next_work(&shared, block) {
            Work::Stop => break,
            Work::Item(item) => worker.handle(item),
            Work::Refresh => worker.refresh(),
            Work::Idle => {
                if worker.publish() {
                    wake();
                }
                block = true;
                continue;
            }
        }
        block = false;
    }
}

/// The fleet as one live [`Model`]: start it, read [`Fleet::snapshot`] after `wake`, and change
/// it with [`Fleet::act`], [`Fleet::rpc`] and [`Fleet::refresh`].
pub struct Fleet {
    shared: Arc<Shared>,
    client: Arc<ControlClient>,
    worker: Option<JoinHandle<()>>,
    tickets: AtomicU64,
}

impl std::fmt::Debug for Fleet {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Fleet").finish_non_exhaustive()
    }
}

/// Decoded outcome of one `OP_SEND` [`Reply`] from [`Fleet::send_message`].
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct SendOutcome {
    /// Wire status string (e.g. `"typed"`, `"idle"`, `"held"`, `"processing"`).
    pub status: String,
    /// Optional detail returned by the bus.
    pub detail: String,
    /// True when the bus held the message instead of typing it immediately.
    pub held: bool,
    /// Number of messages currently held for this agent when `held` is true.
    pub held_count: i64,
    /// Condition until which the message is held (e.g. `"idle"`, `"turn_end"`).
    pub held_until: String,
    /// Number of characters/bytes typed immediately into the agent's terminal.
    pub typed: i64,
}

/// Decodes a [`Reply`] returned for [`Fleet::send_message`] (`OP_SEND`).
pub fn decode_send_reply(reply: &Reply) -> Result<SendOutcome, String> {
    let raw = match &reply.result {
        Ok(raw) if !raw.is_empty() => raw,
        Ok(_) => return Err("empty send reply".to_owned()),
        Err(err) => return Err(err.clone()),
    };
    let val: serde_json::Value =
        serde_json::from_str(raw).map_err(|e| format!("bad send reply: {e}"))?;
    let Some(obj) = val.as_object() else {
        return Err("bad send reply: expected JSON object".to_owned());
    };
    let str_field = |k: &str| {
        obj.get(k)
            .and_then(serde_json::Value::as_str)
            .unwrap_or_default()
            .to_owned()
    };
    Ok(SendOutcome {
        status: str_field("status"),
        detail: str_field("detail"),
        held: obj
            .get("held")
            .and_then(serde_json::Value::as_bool)
            .unwrap_or(false),
        held_count: obj
            .get("held_count")
            .and_then(serde_json::Value::as_i64)
            .unwrap_or(0),
        held_until: str_field("held_until"),
        typed: obj
            .get("typed")
            .and_then(serde_json::Value::as_i64)
            .unwrap_or(0),
    })
}

/// Decodes a [`Reply`] returned for [`Fleet::spawn_agent`] (`OP_SPAWN`).
pub fn decode_spawn_reply(reply: &Reply) -> Result<SpawnResponse, String> {
    let raw = match &reply.result {
        Ok(raw) if !raw.is_empty() => raw,
        Ok(_) => return Err("empty spawn reply".to_owned()),
        Err(err) => return Err(err.clone()),
    };
    serde_json::from_str::<SpawnResponse>(raw).map_err(|e| format!("bad spawn reply: {e}"))
}

/// Decoded outcome of one `OP_READ_FILE` [`Reply`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ReadFileOutcome {
    /// File fit within `max_bytes` and decoded cleanly from base64.
    Loaded {
        /// Resolved path read on the serving host.
        path: String,
        /// Exact raw file bytes.
        bytes: Vec<u8>,
    },
    /// File exceeded the requested soft cap; callers may prompt and retry up to `ceiling_bytes`.
    TooLarge {
        path: String,
        size: u64,
        max_bytes: u64,
        ceiling_bytes: u64,
    },
}

/// Decodes a [`Reply`] returned for [`Fleet::read_file`] (`OP_READ_FILE`).
pub fn decode_read_file_reply(reply: &Reply) -> Result<ReadFileOutcome, String> {
    let raw = match &reply.result {
        Ok(raw) if !raw.is_empty() => raw,
        Ok(_) => return Err("empty read_file reply".to_owned()),
        Err(err) => return Err(err.clone()),
    };
    let resp: ReadFileResponse =
        serde_json::from_str(raw).map_err(|e| format!("bad read_file reply: {e}"))?;
    if resp.too_large {
        return Ok(ReadFileOutcome::TooLarge {
            path: resp.path,
            size: resp.size,
            max_bytes: resp.max_bytes,
            ceiling_bytes: resp.ceiling_bytes,
        });
    }
    let bytes = resp
        .decode_content()
        .map_err(|e| format!("bad read_file content: {e}"))?;
    Ok(ReadFileOutcome::Loaded {
        path: resp.path,
        bytes,
    })
}

impl Fleet {
    /// Connects to `socket` as `client_name` (reconnecting on its own) and follows `slices`.
    ///
    /// # Errors
    /// When the client or its worker thread cannot start.
    pub fn start(
        socket: PathBuf,
        client_name: &str,
        wake: Wake,
        slices: &[Slice],
    ) -> Result<Self, String> {
        let shared = Arc::new(Shared::new());
        let sink_shared = Arc::clone(&shared);
        let sink: ControlSink = Arc::new(move |note| {
            if queue_note(&mut lock(&sink_shared.inbox), note) {
                sink_shared.ready.notify_one();
            }
        });
        let client = Arc::new(
            ControlClient::start_with_client_name(socket, client_name, sink)
                .map_err(|e| format!("control.sock client failed: {e}"))?,
        );
        let worker = Worker::new(Arc::clone(&client), slices, Arc::clone(&shared));
        let handle = thread::Builder::new()
            .name("fleet-client".to_owned())
            .spawn(move || run_worker(worker, &wake))
            .map_err(|e| {
                client.close();
                format!("fleet worker failed to start: {e}")
            })?;
        Ok(Self {
            shared,
            client,
            worker: Some(handle),
            tickets: AtomicU64::new(0),
        })
    }

    /// The model as last published.
    #[must_use]
    pub fn snapshot(&self) -> Arc<Snapshot> {
        Arc::clone(&lock(&self.shared.snapshot))
    }

    /// The bus's `stream.sock`: the one its last `hello` named, else beside `control.sock`.
    #[must_use]
    pub fn stream_socket(&self) -> PathBuf {
        self.snapshot()
            .stream_socket
            .clone()
            .unwrap_or_else(|| self.client.socket_path().with_file_name("stream.sock"))
    }

    /// The bus's optional `data.sock` as its last `hello` named it (`None` when omitted).
    #[must_use]
    pub fn data_socket(&self) -> Option<PathBuf> {
        self.snapshot().data_socket.clone()
    }

    /// Reads the wanted slices again (from the bus's cache).
    pub fn refresh(&self) {
        self.shared.push(|i| i.refresh = true);
    }

    /// Runs `f` on the model in the worker and carries out the effect it returns (reads, or an
    /// action's `rpc`, whose result lands back in the model).
    pub fn act(&self, f: impl FnOnce(&mut Model) -> Effect + Send + 'static) {
        self.shared
            .push(|i| i.items.push_back(Item::Act(Box::new(f))));
    }

    /// Sends `rpc op` to `host` (the local host's name and `""` both mean local; `"tasks"` the
    /// task store). Its [`Reply`] comes from [`Fleet::take_replies`] after a wake.
    pub fn rpc(&self, host: &str, op: &str, payload: serde_json::Value) -> u64 {
        let ticket = self.tickets.fetch_add(1, Ordering::Relaxed) + 1;
        let item = Item::Rpc {
            ticket,
            target: host.to_owned(),
            op: op.to_owned(),
            payload,
        };
        self.shared.push(|i| i.items.push_back(item));
        ticket
    }

    /// Requests the trailing page of `agent`'s transcript on `host` (`OP_TRANSCRIPT`).
    pub fn request_transcript(&self, host: &str, agent: &str, max_bytes: usize) -> u64 {
        let req = TranscriptRequest {
            agent: agent.to_owned(),
            tail: true,
            max_bytes,
            ..TranscriptRequest::default()
        };
        let payload = serde_json::to_value(req).expect("TranscriptRequest serializes");
        self.rpc(host, OP_TRANSCRIPT, payload)
    }

    /// Answers a waiting permission prompt on `agent@host` (`OP_RESPOND`).
    ///
    /// Pass the agent's `status_at` captured when the user initiated the action as
    /// `expect_prompt` so the bus refuses the answer if the prompt changed in flight.
    pub fn respond(&self, host: &str, agent: &str, kind: RespondKind, expect_prompt: &str) -> u64 {
        let req = RespondRequest {
            agent: agent.to_owned(),
            response: kind.wire_response().to_owned(),
            force: false,
            expect_tool: String::new(),
            expect_prompt: expect_prompt.to_owned(),
            text: String::new(),
        };
        let payload = serde_json::to_value(req).expect("RespondRequest serializes");
        self.rpc(host, OP_RESPOND, payload)
    }

    /// Cleans up one agent on `host` (`OP_CLEANUP`, local or remote).
    pub fn cleanup_agent(&self, host: &str, agent: &str) -> u64 {
        let req = CleanupRequest {
            agent: agent.to_owned(),
            cleaned_by: String::new(),
        };
        let payload = serde_json::to_value(req).expect("CleanupRequest serializes");
        self.rpc(host, OP_CLEANUP, payload)
    }

    /// Revives an ended agent on `host` (`OP_REVIVE`, local or remote).
    pub fn revive_agent(&self, host: &str, agent: &str) -> u64 {
        let req = ReviveRequest {
            agent: agent.to_owned(),
            ..ReviveRequest::default()
        };
        let payload = serde_json::to_value(req).expect("ReviveRequest serializes");
        self.rpc(host, OP_REVIVE, payload)
    }

    /// Resumes an ended agent on `host` (`OP_RESUME`, local or remote).
    pub fn resume_agent(&self, host: &str, agent: &str) -> u64 {
        let req = ResumeRequest {
            agent: agent.to_owned(),
            resumed_by: String::new(),
        };
        let payload = serde_json::to_value(req).expect("ResumeRequest serializes");
        self.rpc(host, OP_RESUME, payload)
    }

    /// Stops tracking local-host sessions (`OP_MANAGE_UNTRACK`, always local bus).
    pub fn untrack_local_sessions(&self, keys: Vec<String>, force: bool) -> u64 {
        let req = ManageUntrackRequest {
            keys,
            force,
            ..ManageUntrackRequest::default()
        };
        let payload = serde_json::to_value(req).expect("ManageUntrackRequest serializes");
        self.rpc("", OP_MANAGE_UNTRACK, payload)
    }

    /// Re-tracks local-host sessions (`OP_MANAGE_TRACK`, always local bus).
    pub fn track_local_sessions(&self, keys: Vec<String>) -> u64 {
        let req = ManageTrackRequest { keys, all: false };
        let payload = serde_json::to_value(req).expect("ManageTrackRequest serializes");
        self.rpc("", OP_MANAGE_TRACK, payload)
    }

    /// Sends a human-originated message (`from: "user"`) to `agent` on `host` (`OP_SEND`).
    ///
    /// When `now` is `false`, the bus holds the message while the agent is busy and delivers it
    /// once the current step/turn ends; when `now` is `true`, the bus types it immediately.
    /// Replies decode via [`decode_send_reply`].
    pub fn send_message(&self, host: &str, agent: &str, message: &str, now: bool) -> u64 {
        let payload = serde_json::json!({
            "agent": agent,
            "message": message,
            "from": "user",
            "now": now,
        });
        self.rpc(host, OP_SEND, payload)
    }

    /// Spawns a new fleet agent over `control.sock` (`OP_SPAWN`, local or remote).
    ///
    /// Validates `req` through [`agent_manager_core::spawn::validate_spawn`] before enqueueing.
    /// Local-only flags (`trust_workspace`, `skip_permissions`) are honored only when targeting
    /// the local host (`req.host` is `None`/empty or matches the bus's `local_host`). Replies
    /// decode via [`decode_spawn_reply`].
    pub fn spawn_agent(&self, req: &SpawnRequest) -> Result<u64, String> {
        agent_manager_core::spawn::validate_spawn(req)?;
        let target = req.host.as_deref().unwrap_or("");
        let payload = serde_json::to_value(req).expect("SpawnRequest serializes");
        Ok(self.rpc(target, OP_SPAWN, payload))
    }

    /// Reads one bounded regular file on `host` (`OP_READ_FILE`, empty `host` = local bus).
    /// `max_bytes == 0` uses the bus default (2 MiB); replies decode via
    /// [`decode_read_file_reply`].
    pub fn read_file(&self, host: &str, path: &str, max_bytes: u64) -> u64 {
        let req = ReadFileRequest {
            path: path.to_owned(),
            max_bytes,
        };
        let payload = serde_json::to_value(req).expect("ReadFileRequest serializes");
        self.rpc(host, OP_READ_FILE, payload)
    }

    /// Paused, the fleet unsubscribes, drops events with no wake and reads nothing (for a screen
    /// that is off); unpaused, it subscribes again and reads afresh once.
    pub fn set_paused(&self, paused: bool) {
        self.shared.push(|i| {
            i.paused = paused;
            i.items.push_back(Item::Pause(paused));
        });
    }

    /// Whether any replies to [`Fleet::rpc`] are waiting for [`Fleet::take_replies`].
    #[must_use]
    pub fn has_replies(&self) -> bool {
        !lock(&self.shared.replies).is_empty()
    }

    /// Replies to [`Fleet::rpc`] that arrived since the last call, in arrival order.
    #[must_use]
    pub fn take_replies(&self) -> Vec<Reply> {
        std::mem::take(&mut lock(&self.shared.replies))
    }
}

impl Drop for Fleet {
    fn drop(&mut self) {
        // Close first so a blocked write fails now instead of stalling teardown.
        self.client.close();
        self.shared.push(|i| i.stopped = true);
        // A `wake` that held the last handle drops it on the worker, which then stops itself.
        if let Some(handle) = self.worker.take() {
            if handle.thread().id() != thread::current().id() {
                let _ = handle.join();
            }
        }
    }
}

#[cfg(test)]
#[path = "fleet_tests.rs"]
mod tests;
