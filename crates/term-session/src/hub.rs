//! Namespace connection hub: owns `termd-client`, routes per-terminal frames onto dedicated
//! session threads, tracks daemon restarts/disconnects, and spawns/adopts/kills terminals.

use crate::coalesce::CoalescePolicy;
use crate::conn::PanelConnState;
use crate::inbox::{Backlog, SessionInbox};
use crate::session::{
    run_ack_worker, run_async_cmd_worker, AckQueue, AsyncCmd, AsyncCmdQueue, CachedLease,
    TerminalSession,
};
use glyph_vt::Theme;
use local_sock::sync::Locked;
use std::collections::{BTreeMap, HashMap};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use termd_client::{
    subscribe_raw, Colors, ConnectOptions, Create, Error, Event, IfExists, Mode, Role, Subscribe,
    Subscription, Suspend, Target, TermInfo, Termd, TermdHandle, Welcome, WelcomeExt,
    DEFAULT_PACE_HZ, MAX_PACE_HZ, MIN_PACE_HZ,
};

/// Current lifecycle state of the underlying `g3d-termd` connection.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum DaemonState {
    /// Connected to a live brain (`restarted` becomes `true` once at least one restart was ridden).
    Connected {
        instance: Option<String>,
        generation: Option<u64>,
        restarted: bool,
    },
    /// Socket dropped recoverably (`ERROR restart` or bare EOF); dialing to restore.
    Reconnecting {
        planned: bool,
        code: Option<String>,
        reason: String,
    },
    /// Daemon connection ended permanently (namespace stopped, `brain_failed`, instance replaced,
    /// bus dial refusal, or no holder listening).
    Gone {
        restart: bool,
        code: Option<String>,
        message: String,
    },
}

/// Which `subscribe.mode` a [`SessionHub`] asks for on the terminals it shows.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum SubscribeMode {
    /// `cells` (protocol 1.15 leading-edge `pace_hz` + IO sliding-window `FRAME_ACK`, no local VT
    /// parse); requires a daemon advertising [`WelcomeExt::paces_cells`] (feature `cells` at
    /// protocol 1.15 or newer), and fails with an error before anything is asked of an older
    /// daemon.
    #[default]
    Auto,
    /// Always `raw`: `g3d-termd` sends PTY bytes and the session parses them with `glyph-vt`
    /// (for differential parity tests and explicit raw consumers).
    Raw,
    /// Always `cells`; with a daemon older than protocol 1.15 the subscribe is an error here,
    /// before anything is asked of the daemon.
    Cells,
}

/// Configuration for [`SessionHub::connect_with`].
#[derive(Clone, Debug)]
pub struct HubOptions {
    pub client_name: String,
    pub connect: ConnectOptions,
    pub theme: Theme,
    pub coalesce: CoalescePolicy,
    pub subscribe_mode: SubscribeMode,
    /// Default leading-edge `pace_hz` passed on `Mode::Cells` `Subscribe` (`1..=1000`, default
    /// `60`). Individual spawns/attaches may override it and live sessions may update it via
    /// [`TerminalSession::set_pace_hz`].
    pub pace_hz: u16,
}

impl Default for HubOptions {
    fn default() -> Self {
        Self {
            client_name: "term-session".into(),
            connect: ConnectOptions::default(),
            theme: Theme::default(),
            coalesce: CoalescePolicy::default(),
            subscribe_mode: SubscribeMode::default(),
            pace_hz: DEFAULT_PACE_HZ,
        }
    }
}

/// Parameters for [`SessionHub::spawn`].
#[derive(Clone, Debug)]
pub struct SpawnOptions {
    pub id: String,
    pub argv: Option<Vec<String>>,
    pub cols: u16,
    pub rows: u16,
    pub cwd: Option<String>,
    pub env: Option<BTreeMap<String, Option<String>>>,
    pub env_base: Option<BTreeMap<String, String>>,
    pub if_exists: Option<IfExists>,
    pub scrollback_bytes: Option<u64>,
    pub colors: Option<Colors>,
    pub cell_px: Option<[u32; 2]>,
    /// Optional initial `pace_hz` override for `Mode::Cells` (`None` uses [`HubOptions::pace_hz`]).
    pub pace_hz: Option<u16>,
}

impl SpawnOptions {
    /// Default login-shell spawn options for terminal `id` at `(cols, rows)`.
    pub fn shell(id: impl Into<String>, cols: u16, rows: u16) -> Self {
        Self {
            id: id.into(),
            argv: None,
            cols,
            rows,
            cwd: None,
            env: None,
            env_base: None,
            if_exists: None,
            scrollback_bytes: None,
            colors: None,
            cell_px: None,
            pace_hz: None,
        }
    }
}

/// The most handles a hub stashes early frames for at once.
const EARLY_HANDLES_MAX: usize = 64;

struct RoutingTable {
    inboxes: HashMap<u32, Arc<SessionInbox>>,
    /// What arrived for a handle between the daemon's answer to its subscribe and the session's
    /// inbox being installed: a backlog under the inbox's own bound and rule
    /// ([`crate::inbox`]), handed to the inbox at install with whatever gap it has (the session
    /// then asks for a whole screen, as after an overflow of its inbox).
    early: HashMap<u32, Backlog>,
    pending_subscribes: usize,
}

impl RoutingTable {
    fn install(&mut self, handle: u32, inbox: Arc<SessionInbox>) {
        if let Some(stash) = self.early.remove(&handle) {
            inbox.adopt(stash);
        }
        self.inboxes.insert(handle, inbox);
    }

    /// With no subscribe in flight nothing can claim a stash: every install happens inside one
    /// (`PendingSubscribeGuard`). What is stashed then belongs to a subscribe that gave up (its
    /// answer came after the request timeout) or to a handle this hub never asked for.
    fn prune_early(&mut self) {
        if self.pending_subscribes == 0 {
            self.early.clear();
        }
    }

    /// Keeps `ev` for a handle whose session is not installed yet, if a subscribe that could
    /// install it is in flight.
    fn stash(&mut self, handle: u32, ev: Event, max_bytes: usize) {
        if self.pending_subscribes == 0 {
            return;
        }
        if self.early.len() < EARLY_HANDLES_MAX || self.early.contains_key(&handle) {
            self.early.entry(handle).or_default().push(ev, max_bytes);
        }
    }
}

struct PendingSubscribeGuard<'a> {
    inner: &'a HubInner,
    remaining: usize,
}

impl PendingSubscribeGuard<'_> {
    fn finish_one(&mut self, handle: u32, inbox: Arc<SessionInbox>) {
        let mut table = self.inner.routing.locked();
        table.install(handle, inbox);
        if self.remaining > 0 {
            self.remaining -= 1;
            table.pending_subscribes = table.pending_subscribes.saturating_sub(1);
            table.prune_early();
        }
    }

    fn finish(mut self, handle: u32, inbox: Arc<SessionInbox>) {
        self.finish_one(handle, inbox);
    }
}

impl Drop for PendingSubscribeGuard<'_> {
    fn drop(&mut self) {
        if self.remaining == 0 {
            return;
        }
        let mut table = self.inner.routing.locked();
        table.pending_subscribes = table.pending_subscribes.saturating_sub(self.remaining);
        self.remaining = 0;
        table.prune_early();
    }
}

struct DaemonTracking {
    state: DaemonState,
}

pub(crate) struct HubInner {
    termd_handle: TermdHandle,
    routing: Mutex<RoutingTable>,
    daemon: Mutex<DaemonTracking>,
    async_queue: Arc<AsyncCmdQueue>,
    async_worker: Mutex<Option<JoinHandle<()>>>,
    /// Accumulating IO sliding-window acks (`FRAME_ACK`), and the dedicated thread that writes them
    /// ([`AckQueue`]).
    acks: Arc<AckQueue>,
    ack_worker: Mutex<Option<JoinHandle<()>>>,
    router_thread: Mutex<Option<JoinHandle<()>>>,
    #[cfg(all(test, target_os = "linux"))]
    router_tid: std::sync::atomic::AtomicU64,
    closing: AtomicBool,
    theme: Mutex<Theme>,
    options: HubOptions,
    wake: Arc<dyn Fn() + Send + Sync>,
}

impl Drop for HubInner {
    fn drop(&mut self) {
        self.closing.store(true, Ordering::Release);
        self.async_queue.close();
        self.acks.close();
        {
            let table = self.routing.locked();
            for inbox in table.inboxes.values() {
                inbox.close();
            }
        }
        self.termd_handle.close();
        for thread in [&self.router_thread, &self.async_worker, &self.ack_worker] {
            if let Some(join) = thread.locked().take() {
                if join.thread().id() != thread::current().id() {
                    let _ = join.join();
                }
            }
        }
    }
}

impl HubInner {
    /// The one cells-vs-raw check for every subscribe this hub sends
    /// ([`SessionHub::spawn`] and every attach path through `prepare_subscribe`).
    ///
    /// A `raw` request becomes `cells` under [`SubscribeMode::Auto`] and
    /// [`SubscribeMode::Cells`]; `history_rows` is dropped from a `cells` request (the daemon
    /// ignores it; scrollback comes from `Op::View`) and `pace_hz` is populated (clamped
    /// `1..=1000`, defaulting to [`HubOptions::pace_hz`]). [`SubscribeMode::Raw`] leaves a raw
    /// request raw.
    ///
    /// Any `cells` request against a daemon that does not support protocol 1.15 paced cells
    /// ([`WelcomeExt::paces_cells`]: feature `cells` at protocol 1.15 or newer) is an error
    /// before anything is asked of the daemon.
    pub(crate) fn negotiate_mode(
        &self,
        req: &mut Subscribe,
        welcome: &Welcome,
    ) -> Result<(), Error> {
        if req.mode == Mode::Raw {
            match self.options.subscribe_mode {
                SubscribeMode::Raw => {}
                SubscribeMode::Auto | SubscribeMode::Cells => req.mode = Mode::Cells,
            }
        }
        if req.mode == Mode::Cells {
            if !welcome.paces_cells() {
                return Err(Error::Protocol(format!(
                    "g3d-termd {:?} ({}) does not support protocol 1.15 paced cells (feature \
                     \"cells\" at protocol 1.15): upgrade it, or subscribe raw",
                    welcome.proto, welcome.daemon
                )));
            }
            req.history_rows = None;
            let hz = req
                .pace_hz
                .unwrap_or(self.options.pace_hz)
                .clamp(MIN_PACE_HZ, MAX_PACE_HZ);
            req.pace_hz = Some(hz);
        } else {
            req.pace_hz = None;
        }
        Ok(())
    }

    pub(crate) fn termd_handle(&self) -> TermdHandle {
        self.termd_handle.clone()
    }

    pub(crate) fn wake_fn(&self) -> Arc<dyn Fn() + Send + Sync> {
        Arc::clone(&self.wake)
    }

    pub(crate) fn is_closing(&self) -> bool {
        self.closing.load(Ordering::Acquire)
    }

    pub(crate) fn current_theme(&self) -> Theme {
        self.theme.locked().clone()
    }

    pub(crate) fn set_theme(&self, theme: Theme) {
        *self.theme.locked() = theme;
    }

    pub(crate) fn send_async(&self, cmd: AsyncCmd) {
        self.async_queue.push(cmd);
    }

    /// Accumulates `count` IO sliding-window acks (`FRAME_ACK`) for `handle`, written on the
    /// dedicated `"term-session-ack"` thread.
    pub(crate) fn send_ack(&self, handle: u32, count: u32) {
        self.acks.push(handle, count);
    }

    /// Returns once the async worker has sent every command queued before this call and termd
    /// has answered it, so a subscribe never overtakes the unsubscribe of a session dropped just
    /// before it (`already_subscribed`). At once when the hub is closing. Never call it from the
    /// async worker.
    fn after_queued(&self) {
        let (done, sent) = std::sync::mpsc::sync_channel(1);
        self.send_async(AsyncCmd::Barrier { done });
        let _ = sent.recv();
    }

    fn begin_subscribe_n(&self, count: usize) -> PendingSubscribeGuard<'_> {
        let mut table = self.routing.locked();
        table.pending_subscribes += count;
        PendingSubscribeGuard {
            inner: self,
            remaining: count,
        }
    }

    pub(crate) fn unregister_session(&self, handle: u32) {
        let mut table = self.routing.locked();
        table.inboxes.remove(&handle);
        table.early.remove(&handle);
    }
}

/// Shared connection to one `g3d-termd` namespace (local or remote via `Target::BusStream`) that
/// spawns, adopts, and routes frames to per-terminal [`TerminalSession`] worker threads.
#[derive(Clone)]
pub struct SessionHub {
    inner: Arc<HubInner>,
}

impl SessionHub {
    /// Connects to an already-running daemon or `Target::BusStream` without starting a local daemon.
    pub fn connect_with(
        target: &Target,
        options: HubOptions,
        wake: Arc<dyn Fn() + Send + Sync>,
    ) -> Result<Self, Error> {
        let termd = Termd::connect_with(
            target,
            &options.client_name,
            options.connect.clone(),
            Box::new(|| {}),
        )?;
        Self::from_termd(termd, options, wake)
    }

    fn from_termd(
        termd: Termd,
        options: HubOptions,
        wake: Arc<dyn Fn() + Send + Sync>,
    ) -> Result<Self, Error> {
        let termd_handle = termd.handle();
        let welcome = termd_handle.welcome();
        let async_queue = Arc::new(AsyncCmdQueue::new());
        let worker_queue = Arc::clone(&async_queue);
        let cmd_termd = termd_handle.clone();
        let async_worker = thread::Builder::new()
            .name("term-session-io".into())
            .spawn(move || run_async_cmd_worker(cmd_termd, worker_queue))
            .map_err(Error::Io)?;
        let acks = Arc::new(AckQueue::new());
        let ack_worker = {
            let (termd, acks) = (termd_handle.clone(), Arc::clone(&acks));
            thread::Builder::new()
                .name("term-session-ack".into())
                .spawn(move || run_ack_worker(termd, acks))
                .map_err(Error::Io)?
        };

        let inner = Arc::new(HubInner {
            termd_handle,
            routing: Mutex::new(RoutingTable {
                inboxes: HashMap::new(),
                early: HashMap::new(),
                pending_subscribes: 0,
            }),
            daemon: Mutex::new(DaemonTracking {
                state: DaemonState::Connected {
                    instance: welcome.instance.clone(),
                    generation: welcome.generation,
                    restarted: false,
                },
            }),
            async_queue,
            async_worker: Mutex::new(Some(async_worker)),
            acks,
            ack_worker: Mutex::new(Some(ack_worker)),
            router_thread: Mutex::new(None),
            #[cfg(all(test, target_os = "linux"))]
            router_tid: std::sync::atomic::AtomicU64::new(0),
            closing: AtomicBool::new(false),
            theme: Mutex::new(options.theme.clone()),
            options,
            wake,
        });

        let weak_inner = Arc::downgrade(&inner);
        let router = thread::Builder::new()
            .name("term-session-router".into())
            .spawn(move || router_loop(termd, weak_inner))
            .map_err(Error::Io)?;
        *inner.router_thread.locked() = Some(router);

        Ok(Self { inner })
    }

    /// Underlying `termd-client` request handle.
    pub fn client(&self) -> TermdHandle {
        self.inner.termd_handle()
    }

    /// Closes the underlying `termd` connection immediately.
    pub(crate) fn shutdown(&self) {
        self.inner.closing.store(true, Ordering::Release);
        self.inner.async_queue.close();
        self.inner.acks.close();
        {
            let table = self.inner.routing.locked();
            for inbox in table.inboxes.values() {
                inbox.close();
            }
        }
        self.inner.termd_handle.close();
    }

    /// Updates the default [`Theme`] applied to newly spawned or adopted terminals.
    pub fn set_theme(&self, theme: Theme) {
        self.inner.set_theme(theme);
    }

    /// Latest `WELCOME` handshake from `g3d-termd`.
    pub fn welcome(&self) -> Welcome {
        self.inner.termd_handle().welcome()
    }

    /// Current daemon connection state (`Connected`, `Reconnecting`, or `Gone`).
    pub fn daemon_state(&self) -> DaemonState {
        self.inner.daemon.locked().state.clone()
    }

    /// Lists all live terminals in the connected namespace.
    pub fn list(&self) -> Result<Vec<TermInfo>, Error> {
        self.inner.termd_handle().list()
    }

    /// Subscribes to existing terminal `id` with `role`, optional owner `size`, and `history_rows`.
    pub fn attach_with_role(
        &self,
        id: &str,
        role: Role,
        size: Option<(u16, u16)>,
        history_rows: u32,
    ) -> Result<TerminalSession, Error> {
        self.attach_with_role_and_pace(id, role, size, history_rows, None)
    }

    /// Subscribes to existing terminal `id` with an optional initial `pace_hz` override for
    /// `Mode::Cells` (`None` uses [`HubOptions::pace_hz`]).
    pub fn attach_with_role_and_pace(
        &self,
        id: &str,
        role: Role,
        size: Option<(u16, u16)>,
        history_rows: u32,
        pace_hz: Option<u16>,
    ) -> Result<TerminalSession, Error> {
        let opts = Subscribe {
            history_rows: (history_rows > 0).then_some(history_rows),
            cols: size.map(|pair| pair.0),
            rows: size.map(|pair| pair.1),
            pace_hz,
            ..subscribe_raw(id, role)
        };
        let effective = self.prepare_subscribe(&opts)?;
        self.inner.after_queued();
        let pending = self.inner.begin_subscribe_n(1);
        let sub = self.inner.termd_handle().subscribe_with(&effective)?;
        let state_events = effective.state_events.unwrap_or(false);
        let cells = effective.mode == Mode::Cells;
        let initial_pace_hz = effective.pace_hz.unwrap_or(0);
        self.start_subscribed_session(
            &effective.id,
            sub,
            state_events,
            cells,
            initial_pace_hz,
            pending,
        )
    }

    fn prepare_subscribe(&self, opts: &Subscribe) -> Result<Subscribe, Error> {
        let welcome = self.inner.termd_handle().welcome();
        let mut effective = opts.clone();
        self.inner.negotiate_mode(&mut effective, &welcome)?;
        if effective.state_events.is_none() && welcome.has_feature("state_table") {
            effective.state_events = Some(true);
        }
        Ok(effective)
    }

    fn start_subscribed_session(
        &self,
        id: &str,
        sub: Subscription,
        state_events: bool,
        cells: bool,
        initial_pace_hz: u16,
        pending: PendingSubscribeGuard<'_>,
    ) -> Result<TerminalSession, Error> {
        let inbox = Arc::new(SessionInbox::new(
            self.inner.options.coalesce.inbox_max_bytes,
        ));
        pending.finish(sub.handle, Arc::clone(&inbox));
        self.spawn_session_with_inbox(id, sub, state_events, cells, initial_pace_hz, inbox)
    }

    fn spawn_session_with_inbox(
        &self,
        id: &str,
        sub: Subscription,
        state_events: bool,
        cells: bool,
        initial_pace_hz: u16,
        inbox: Arc<SessionInbox>,
    ) -> Result<TerminalSession, Error> {
        let welcome = self.inner.termd_handle().welcome();
        let instance = welcome.instance.unwrap_or_default();
        let generation = sub.generation.or(welcome.generation).unwrap_or(0);
        let cols = sub.cols.max(1);
        let rows = sub.rows.max(1);
        let initial_conn_state = PanelConnState::Live {
            instance,
            generation,
        };
        let initial_transient = sub.role == Role::Own && sub.transient.unwrap_or(false);
        let initial_lease = if initial_transient {
            sub.lease.map(|lease| CachedLease {
                generation,
                lease,
                size: Some((cols, rows)),
            })
        } else {
            None
        };
        let initial_durable = sub.role == Role::Own && !initial_transient;

        match TerminalSession::spawn_worker(
            Arc::clone(&self.inner),
            id.to_owned(),
            sub.handle,
            sub.role,
            initial_transient,
            initial_lease,
            initial_durable,
            sub.created_at,
            cols,
            rows,
            initial_conn_state,
            true, // panel_visible
            state_events,
            cells,
            initial_pace_hz,
            self.inner.current_theme(),
            self.inner.options.coalesce,
            inbox,
            self.inner.wake_fn(),
        ) {
            Ok(session) => Ok(session),
            Err(err) => {
                self.inner.unregister_session(sub.handle);
                let _ = self.inner.termd_handle().unsubscribe(sub.handle);
                Err(err)
            }
        }
    }

    /// Creates (or adopts) a terminal in `g3d-termd`, pipelining `create` and `subscribe` in one
    /// socket write, and returns its running [`TerminalSession`].
    pub fn spawn(&self, opts: &SpawnOptions) -> Result<TerminalSession, Error> {
        let create_req = Create {
            id: opts.id.clone(),
            argv: opts.argv.clone(),
            cols: opts.cols,
            rows: opts.rows,
            cwd: opts.cwd.clone(),
            env: opts.env.clone(),
            env_base: opts.env_base.clone(),
            if_exists: opts.if_exists,
            scrollback_bytes: opts.scrollback_bytes,
            colors: opts.colors.clone(),
            cell_px: opts.cell_px,
            label: None,
        };
        let welcome = self.inner.termd_handle().welcome();
        let state_events = welcome.has_feature("state_table");
        let mut sub_req = Subscribe {
            state_events: state_events.then_some(true),
            pace_hz: opts.pace_hz,
            ..subscribe_raw(&opts.id, Role::Own)
        };
        self.inner.negotiate_mode(&mut sub_req, &welcome)?;
        let cells = sub_req.mode == Mode::Cells;
        let initial_pace_hz = sub_req.pace_hz.unwrap_or(0);
        self.inner.after_queued();
        let pending = self.inner.begin_subscribe_n(1);
        let (created, sub) = self
            .inner
            .termd_handle()
            .create_and_subscribe(&create_req, &sub_req)?;
        self.start_subscribed_session(
            &created.id,
            sub,
            state_events,
            cells,
            initial_pace_hz,
            pending,
        )
    }

    /// Queues a single connection-wide `Op::Suspend { handle: None, all: Some(true), suspended }`
    /// frame on this hub's async IO worker (1 frame for all handles on the connection).
    pub fn send_suspend_all(&self, suspended: bool) {
        if !self.inner.termd_handle().welcome().has_feature("suspend") {
            return;
        }
        self.inner.send_async(AsyncCmd::Suspend {
            req: Suspend {
                handle: None,
                all: Some(true),
                suspended,
            },
        });
    }

    /// Reports whether this hub currently has a live writable socket (not reconnecting or gone).
    pub fn is_writable(&self) -> bool {
        !self.inner.is_closing() && self.inner.termd_handle().is_writable()
    }

    /// Kills terminal `id` in `g3d-termd` synchronously.
    pub fn kill(&self, id: &str) -> Result<(), Error> {
        self.inner.termd_handle().kill(id)
    }

    /// (1.13) Sets or clears (`""`) terminal `id`'s shared label in `g3d-termd` synchronously.
    pub fn set_label(&self, id: &str, label: &str) -> Result<termd_client::SetLabelReply, Error> {
        self.inner.termd_handle().set_label(id, label)
    }

    /// Queues a `kill` request for terminal `id` on the background IO thread.
    pub fn send_kill(&self, id: &str) {
        self.inner.send_async(AsyncCmd::Kill { id: id.to_owned() });
    }

    /// Fetches the daemon status document once.
    pub fn status(&self) -> Result<serde_json::Value, Error> {
        self.inner.termd_handle().status()
    }

    /// Kills every terminal in the namespace and stops the daemon.
    pub fn stop(&self) -> Result<(), Error> {
        self.inner.termd_handle().stop()
    }
}

fn router_loop(termd: Termd, weak: std::sync::Weak<HubInner>) {
    #[cfg(all(test, target_os = "linux"))]
    if let Some(inner) = weak.upgrade() {
        if let Ok(stat) = std::fs::read_to_string("/proc/thread-self/stat") {
            if let Some(tid) = stat
                .split_whitespace()
                .next()
                .and_then(|s| s.parse::<u64>().ok())
            {
                inner.router_tid.store(tid, Ordering::Release);
            }
        }
    }

    while let Ok(ev) = termd.events().recv() {
        let Some(inner) = weak.upgrade() else {
            break;
        };
        if inner.is_closing() {
            break;
        }
        dispatch_wire_event(&inner, ev);
    }

    if let Some(inner) = weak.upgrade() {
        if !inner.is_closing() {
            let notify = {
                let mut guard = inner.daemon.locked();
                if matches!(guard.state, DaemonState::Gone { .. }) {
                    false
                } else {
                    let msg = "daemon stopped".to_string();
                    guard.state = DaemonState::Gone {
                        restart: false,
                        code: None,
                        message: msg.clone(),
                    };
                    true
                }
            };
            if notify {
                let table = inner.routing.locked();
                for inbox in table.inboxes.values() {
                    let _ = inbox.push_unbounded(Event::Disconnected {
                        restart: false,
                        code: None,
                        message: "daemon stopped".to_string(),
                    });
                    inbox.close();
                }
                drop(table);
                (inner.wake)();
            }
        }
    }
    drop(termd);
}

fn dispatch_wire_event(inner: &HubInner, ev: Event) {
    let handle = match &ev {
        Event::State { handle, .. }
        | Event::Output { handle, .. }
        | Event::Cells { handle, .. }
        | Event::Repaint { handle, .. }
        | Event::Size { handle, .. }
        | Event::Title { handle, .. }
        | Event::Modes { handle, .. }
        | Event::Bell { handle }
        | Event::Clipboard { handle, .. }
        | Event::Pwd { handle, .. }
        | Event::Role { handle, .. }
        | Event::Owner { handle, .. }
        | Event::Writer { handle, .. }
        | Event::Lagged { handle, .. }
        | Event::Exit { handle, .. }
        | Event::Closed { handle, .. }
        | Event::TermError { handle, .. } => *handle,
        Event::Reconnecting {
            planned,
            code,
            reason,
        } => {
            {
                let mut guard = inner.daemon.locked();
                guard.state = DaemonState::Reconnecting {
                    planned: *planned,
                    code: code.clone(),
                    reason: reason.clone(),
                };
            }
            {
                let table = inner.routing.locked();
                for inbox in table.inboxes.values() {
                    let _ = inbox.push_unbounded(Event::Reconnecting {
                        planned: *planned,
                        code: code.clone(),
                        reason: reason.clone(),
                    });
                }
            }
            (inner.wake)();
            return;
        }
        Event::Reconnected {
            restart,
            instance,
            generation,
        } => {
            {
                let mut guard = inner.daemon.locked();
                guard.state = DaemonState::Connected {
                    instance: instance.clone(),
                    generation: *generation,
                    restarted: true,
                };
            }
            {
                let table = inner.routing.locked();
                for inbox in table.inboxes.values() {
                    let _ = inbox.push_unbounded(Event::Reconnected {
                        restart: *restart,
                        instance: instance.clone(),
                        generation: *generation,
                    });
                }
            }
            (inner.wake)();
            return;
        }
        Event::Disconnected {
            restart,
            code,
            message,
        } => {
            {
                let mut guard = inner.daemon.locked();
                guard.state = DaemonState::Gone {
                    restart: *restart,
                    code: code.clone(),
                    message: message.clone(),
                };
            }
            {
                let table = inner.routing.locked();
                for inbox in table.inboxes.values() {
                    let _ = inbox.push_unbounded(Event::Disconnected {
                        restart: *restart,
                        code: code.clone(),
                        message: message.clone(),
                    });
                    inbox.close();
                }
            }
            (inner.wake)();
            return;
        }
        // Hubs never follow the status document.
        Event::Status(_) => return,
        // The previous brain keeps serving: nothing changes for a hub.
        Event::UpgradeFailed { .. } => return,
    };

    let inbox = {
        let mut table = inner.routing.locked();
        if let Some(inbox) = table.inboxes.get(&handle) {
            Arc::clone(inbox)
        } else {
            table.stash(handle, ev, inner.options.coalesce.inbox_max_bytes);
            return;
        }
    };

    // Never waits: a session that is behind, or whose thread has stopped, drops its own frames
    // (`SessionInbox::push`), and every other terminal of the hub is routed on time.
    let _ = inbox.push(ev);
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::conn::PanelConnState;
    use crate::inbox::WorkerControl;
    use std::sync::mpsc;
    use std::time::Duration;

    /// A scripted raw-mode daemon on a private socket: it answers the handshake and every
    /// request (a subscribe of `t1` with handle 7, of anything else with 8), tells the test each
    /// request's op and handle, and writes whatever frames the test hands it.
    struct MockDaemon {
        frames: mpsc::Sender<Vec<u8>>,
        ops: mpsc::Receiver<(String, u64)>,
        dir: std::path::PathBuf,
        seq: u64,
    }

    impl MockDaemon {
        fn start(tag: &str) -> (Self, Target) {
            use std::io::{Read, Write};
            use std::os::unix::fs::DirBuilderExt;
            use termd_client::frame::{self, ty, FrameDecoder};

            let dir =
                std::path::PathBuf::from(format!("/tmp/g3d-hub-{tag}-{}", std::process::id()));
            let _ = std::fs::remove_dir_all(&dir);
            std::fs::DirBuilder::new().mode(0o700).create(&dir).unwrap();
            let sock = dir.join("termd.sock");
            let listener = std::os::unix::net::UnixListener::bind(&sock).unwrap();
            let (frames, frames_rx) = mpsc::channel::<Vec<u8>>();
            let (ops_tx, ops) = mpsc::channel();
            thread::spawn(move || {
                let (mut stream, _) = listener.accept().unwrap();
                let mut writer = stream.try_clone().unwrap();
                thread::spawn(move || {
                    for bytes in frames_rx {
                        if writer.write_all(&bytes).is_err() {
                            break;
                        }
                    }
                });
                let mut dec = FrameDecoder::default();
                let mut buf = [0u8; 4096];
                loop {
                    match stream.read(&mut buf) {
                        Ok(0) | Err(_) => break,
                        Ok(n) => dec.feed(&buf[..n]),
                    }
                    while let Ok(Some(f)) = dec.next_frame() {
                        let answer = match f.ty {
                            ty::HELLO => frame::encode_json(
                                ty::WELCOME,
                                0,
                                &serde_json::json!({
                                    "proto": [1, 10], "daemon": "mock/1.10", "engine": "direct",
                                    "ns": "mock", "pid": 1, "features": ["raw"],
                                    "max_frame": 65536, "instance": "inst-mock", "generation": 1,
                                }),
                            ),
                            ty::REQUEST => {
                                let v: serde_json::Value =
                                    serde_json::from_slice(&f.payload).unwrap();
                                let op = v["op"].as_str().unwrap_or("").to_owned();
                                let body = if op == "subscribe" {
                                    let handle = if v["id"] == "t1" { 7 } else { 8 };
                                    serde_json::json!({
                                        "req": v["req"], "ok": true, "handle": handle,
                                        "role": "attach", "seq": 1, "cols": 80, "rows": 24,
                                    })
                                } else {
                                    serde_json::json!({"req": v["req"], "ok": true})
                                };
                                let _ = ops_tx.send((op, v["handle"].as_u64().unwrap_or(0)));
                                frame::encode_json(ty::REPLY, 0, &body)
                            }
                            _ => continue,
                        };
                        if stream.write_all(&answer).is_err() {
                            return;
                        }
                    }
                }
            });
            let target = Target::socket(&sock);
            let mock = Self {
                frames,
                ops,
                dir,
                seq: 1,
            };
            (mock, target)
        }

        fn output(&mut self, handle: u32, bytes: &[u8]) {
            self.seq += bytes.len() as u64;
            let frame = termd_client::frame::encode_output(handle, self.seq, bytes);
            self.frames.send(frame).unwrap();
        }

        fn repaint(&mut self, handle: u32, vt: &[u8]) {
            let head = termd_client::frame::RepaintHead {
                seq: self.seq,
                cols: 80,
                rows: 24,
                flags: 0,
            };
            let frame = termd_client::frame::encode_repaint(handle, head, vt);
            self.frames.send(frame).unwrap();
        }

        /// Waits for a request of `op` on `handle`, passing over the others.
        fn wait_op(&self, op: &str, handle: u64) {
            let until = std::time::Instant::now() + Duration::from_secs(10);
            loop {
                let left = until
                    .checked_duration_since(std::time::Instant::now())
                    .unwrap_or_else(|| panic!("the daemon was never sent `{op}` for {handle}"));
                if let Ok((got, on)) = self.ops.recv_timeout(left) {
                    if got == op && on == handle {
                        return;
                    }
                }
            }
        }
    }

    impl Drop for MockDaemon {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.dir);
        }
    }

    /// Two raw terminals, `t1` (handle 7) and `t2` (handle 8), on one hub of a mock daemon, and
    /// the hub's wake as a channel.
    fn two_terminals(
        tag: &str,
    ) -> (
        MockDaemon,
        SessionHub,
        TerminalSession,
        TerminalSession,
        mpsc::Receiver<()>,
    ) {
        let (mock, target) = MockDaemon::start(tag);
        let (wake_tx, wake_rx) = mpsc::channel::<()>();
        let wake_tx = Mutex::new(wake_tx);
        let hub = SessionHub::connect_with(
            &target,
            HubOptions {
                subscribe_mode: SubscribeMode::Raw,
                ..HubOptions::default()
            },
            Arc::new(move || {
                let _ = wake_tx.locked().send(());
            }),
        )
        .expect("connect to the mock daemon");
        let t1 = hub
            .attach_with_role("t1", Role::Attach, None, 0)
            .expect("attach t1");
        let t2 = hub
            .attach_with_role("t2", Role::Attach, None, 0)
            .expect("attach t2");
        (mock, hub, t1, t2, wake_rx)
    }

    fn shown(session: &TerminalSession) -> String {
        let screen = session.screen();
        (0..screen.rows)
            .map(|row| crate::screen_text::row_text(screen, row))
            .collect::<Vec<_>>()
            .join("\n")
    }

    /// Pumps `session` on each wake until `done`, for at most ten seconds.
    fn wait_until(
        session: &mut TerminalSession,
        wake: &mpsc::Receiver<()>,
        what: &str,
        mut done: impl FnMut(&TerminalSession) -> bool,
    ) {
        let until = std::time::Instant::now() + Duration::from_secs(10);
        loop {
            session.pump();
            if done(session) {
                return;
            }
            let left = until
                .checked_duration_since(std::time::Instant::now())
                .unwrap_or_else(|| panic!("never saw: {what}; the screen is {:?}", shown(session)));
            let _ = wake.recv_timeout(left);
        }
    }

    #[test]
    fn a_terminal_whose_thread_failed_says_so_and_its_neighbour_carries_on() {
        let (mut mock, _hub, mut t1, mut t2, wake) = two_terminals("dead");
        mock.output(7, b"ALPHA");
        mock.output(8, b"BRAVO");
        wait_until(&mut t1, &wake, "t1's first output", |s| {
            shown(s).contains("ALPHA")
        });
        wait_until(&mut t2, &wake, "t2's first output", |s| {
            shown(s).contains("BRAVO")
        });

        t1.inbox_for_test()
            .push_control(WorkerControl::FailForTest("made to fail".to_owned()));
        wait_until(
            &mut t1,
            &wake,
            "t1 lost, with the reason",
            |s| matches!(s.conn_state(), PanelConnState::Lost { detail } if detail.contains("made to fail")),
        );

        // Its program keeps printing, twice what its inbox holds, and the neighbour's output
        // that the daemon sends after all of that still arrives.
        let chunk = vec![b'y'; 32 * 1024];
        for _ in 0..128 {
            mock.output(7, &chunk);
        }
        mock.output(8, b" CHARLIE");
        wait_until(
            &mut t2,
            &wake,
            "t2's output behind the dead terminal's flood",
            |s| shown(s).contains("CHARLIE"),
        );
        assert_eq!(
            t1.inbox_for_test().queued_bytes(),
            0,
            "a closed inbox holds nothing"
        );
    }

    #[test]
    fn a_terminal_that_falls_behind_delays_no_neighbour_and_is_caught_up_with_a_repaint() {
        let (mut mock, _hub, mut t1, mut t2, wake) = two_terminals("slow");
        mock.output(7, b"ALPHA");
        mock.output(8, b"BRAVO");
        wait_until(&mut t1, &wake, "t1's first output", |s| {
            shown(s).contains("ALPHA")
        });
        wait_until(&mut t2, &wake, "t2's first output", |s| {
            shown(s).contains("BRAVO")
        });

        // t1's thread stops where it next takes a control, for as long as the test holds this.
        let gate = Arc::new(Mutex::new(()));
        let held = gate.lock().unwrap();
        t1.inbox_for_test()
            .push_control(WorkerControl::StallForTest(Arc::clone(&gate)));

        // Twice what its inbox holds, then the neighbour's output behind it on the same socket.
        let chunk = vec![b'y'; 32 * 1024];
        for _ in 0..128 {
            mock.output(7, &chunk);
        }
        mock.output(8, b" CHARLIE");
        wait_until(
            &mut t2,
            &wake,
            "t2's output behind the slow terminal's flood",
            |s| shown(s).contains("CHARLIE"),
        );
        let bound = HubOptions::default().coalesce.inbox_max_bytes;
        let queued = t1.inbox_for_test().queued_bytes();
        assert!(
            queued <= bound,
            "t1's unread inbox is {queued} B, past its {bound} B bound"
        );

        // Running again, it asks the daemon for the screen whole and shows that, with nothing
        // of the stream that followed the gap.
        drop(held);
        mock.wait_op("repaint", 7);
        mock.repaint(7, b"\x1b[2J\x1b[HWHOLE");
        wait_until(&mut t1, &wake, "t1's repaint", |s| {
            shown(s).contains("WHOLE")
        });
        assert!(!shown(&t1).contains('y'), "the screen is {:?}", shown(&t1));
        assert!(t1.stats().inbox_overflows >= 1);
        mock.output(7, b" and-on");
        wait_until(&mut t1, &wake, "t1's output after the repaint", |s| {
            shown(s).contains("WHOLE and-on")
        });
    }

    /// A terminal's thread falls behind, asks for a repaint, and falls behind again before the
    /// repaint is applied: the second overflow drops that repaint with the rest. It has to be
    /// asked for again, or the terminal applies nothing more for good.
    #[test]
    fn a_repaint_lost_to_a_second_overflow_is_asked_for_again() {
        let (mut mock, _hub, mut t1, mut t2, wake) = two_terminals("twice");
        mock.output(7, b"ALPHA");
        mock.output(8, b"BRAVO");
        wait_until(&mut t1, &wake, "t1's first output", |s| {
            shown(s).contains("ALPHA")
        });
        wait_until(&mut t2, &wake, "t2's first output", |s| {
            shown(s).contains("BRAVO")
        });

        // Held still while twice its inbox arrives: the first overflow.
        let chunk = vec![b'y'; 32 * 1024];
        let first = Arc::new(Mutex::new(()));
        let first_held = first.lock().unwrap();
        t1.inbox_for_test()
            .push_control(WorkerControl::StallForTest(Arc::clone(&first)));
        for _ in 0..128 {
            mock.output(7, &chunk);
        }
        mock.output(8, b" CHARLIE");
        wait_until(&mut t2, &wake, "t2 behind the first flood", |s| {
            shown(s).contains("CHARLIE")
        });

        // Let go, it asks for the screen, and is held again before the answer is applied: the
        // repaint and twice its inbox arrive meanwhile, the second overflow.
        let second = Arc::new(Mutex::new(()));
        let second_held = second.lock().unwrap();
        t1.inbox_for_test()
            .push_control(WorkerControl::StallForTest(Arc::clone(&second)));
        drop(first_held);
        mock.wait_op("repaint", 7);
        mock.repaint(7, b"\x1b[2J\x1b[HDROPPED");
        for _ in 0..128 {
            mock.output(7, &chunk);
        }
        mock.output(8, b" DELTA");
        wait_until(&mut t2, &wake, "t2 behind the second flood", |s| {
            shown(s).contains("DELTA")
        });

        // Let go for good: the screen is asked for a second time and shown when it comes.
        drop(second_held);
        mock.wait_op("repaint", 7);
        mock.repaint(7, b"\x1b[2J\x1b[HWHOLE");
        wait_until(&mut t1, &wake, "t1's second repaint", |s| {
            shown(s).contains("WHOLE")
        });
        assert!(!shown(&t1).contains('y'), "the screen is {:?}", shown(&t1));
        assert_eq!(t1.stats().inbox_overflows, 2);
        mock.output(7, b" and-on");
        wait_until(&mut t1, &wake, "t1's output after the repaint", |s| {
            shown(s).contains("WHOLE and-on")
        });
    }

    fn empty_table(pending_subscribes: usize) -> RoutingTable {
        RoutingTable {
            inboxes: HashMap::new(),
            early: HashMap::new(),
            pending_subscribes,
        }
    }

    fn kib_of_output(handle: u32, seq: u64) -> Event {
        Event::Output {
            handle,
            seq,
            bytes: vec![b'y'; 1024],
        }
    }

    #[test]
    fn frames_for_a_handle_no_subscribe_can_claim_are_not_kept() {
        // No subscribe in flight: nothing will ever install handle 9.
        let mut table = empty_table(0);
        table.stash(9, kib_of_output(9, 0), 1 << 20);
        assert!(table.early.is_empty());

        // One in flight: the frame may be its terminal's first, so it is kept...
        table.pending_subscribes = 1;
        table.stash(9, kib_of_output(9, 0), 1 << 20);
        assert!(!table.early[&9].is_empty());
        // ...until that subscribe ends without installing it.
        table.pending_subscribes = 0;
        table.prune_early();
        assert!(table.early.is_empty());
    }

    #[test]
    fn a_stash_is_held_to_the_inbox_bound_and_tells_the_session_its_stream_was_cut() {
        let mut table = empty_table(1);
        // The terminal's first state, then far more output than an inbox holds.
        table.stash(
            7,
            Event::Title {
                handle: 7,
                title: "first".into(),
            },
            4096,
        );
        for seq in 0..64 {
            table.stash(7, kib_of_output(7, seq), 4096);
            assert!(table.early[&7].bytes() <= 4096 + 128);
        }
        let inbox = Arc::new(SessionInbox::new(4096));
        table.install(7, Arc::clone(&inbox));
        let mut out = Vec::new();
        let drained = inbox.drain_batch(&mut out, usize::MAX);
        assert!(drained.gap, "the session is not told of the gap");
        assert!(
            matches!(out.first(), Some(Event::Title { title, .. }) if title == "first"),
            "what a repaint cannot restate went with the screen content: {out:?}"
        );
        assert!(
            matches!(out.last(), Some(Event::Output { seq: 63, .. })),
            "the newest frames are the ones kept"
        );

        // A stash that fit is replayed whole and marks nothing.
        table.pending_subscribes = 1;
        table.stash(8, kib_of_output(8, 0), 4096);
        let whole = Arc::new(SessionInbox::new(4096));
        table.install(8, Arc::clone(&whole));
        let mut out = Vec::new();
        assert!(!whole.drain_batch(&mut out, usize::MAX).gap);
        assert_eq!(out.len(), 1);
    }

    #[test]
    fn a_stash_past_the_inbox_bound_installs_without_a_reader() {
        let mut table = empty_table(1);
        // Four times the bound, as connection events may make one: put in without the bound.
        let mut stashed = Backlog::default();
        for seq in 0..16u64 {
            stashed.push_unbounded(kib_of_output(7, seq));
        }
        table.early.insert(7, stashed);
        let inbox = Arc::new(SessionInbox::new(4096));
        let (done, installed) = mpsc::channel();
        let into = Arc::clone(&inbox);
        thread::spawn(move || {
            table.install(7, into);
            let _ = done.send(table);
        });
        let table = installed
            .recv_timeout(Duration::from_secs(5))
            .expect("installing a stash past the inbox bound waited for a reader");
        assert!(table.inboxes.contains_key(&7) && table.early.is_empty());
        let mut out = Vec::new();
        inbox.drain_batch(&mut out, usize::MAX);
        let seqs: Vec<u64> = out
            .iter()
            .map(|ev| match ev {
                Event::Output { seq, .. } => *seq,
                other => panic!("unexpected {other:?}"),
            })
            .collect();
        assert_eq!(seqs, (0..16).collect::<Vec<_>>());
    }

    #[cfg(unix)]
    #[test]
    fn router_thread_has_zero_idle_wakeups_and_exits_promptly_on_drop_and_shutdown() {
        use std::io::{Read, Write};
        use std::os::unix::fs::PermissionsExt;
        use std::os::unix::net::UnixListener;
        use std::path::PathBuf;
        use std::sync::atomic::{AtomicU64, Ordering as AtomicOrdering};
        use termd_client::frame::{self, ty, FrameDecoder};

        struct ScratchDir(PathBuf);
        impl Drop for ScratchDir {
            fn drop(&mut self) {
                let _ = std::fs::remove_dir_all(&self.0);
            }
        }
        static SEQ: AtomicU64 = AtomicU64::new(0);
        let dir = ScratchDir(PathBuf::from(format!(
            "/tmp/g3d-hi-{}-{}",
            std::process::id(),
            SEQ.fetch_add(1, AtomicOrdering::Relaxed)
        )));
        std::fs::create_dir_all(&dir.0).unwrap();
        std::fs::set_permissions(&dir.0, std::fs::Permissions::from_mode(0o700)).unwrap();
        let sock_path = dir.0.join("termd.sock");
        let listener = UnixListener::bind(&sock_path).unwrap();

        let (eof_tx, eof_rx) = mpsc::channel::<usize>();
        let server = thread::spawn(move || {
            for conn_idx in 0..3usize {
                let Ok((mut s, _)) = listener.accept() else {
                    break;
                };
                let mut dec = FrameDecoder::default();
                let mut buf = [0u8; 4096];
                loop {
                    let n = match s.read(&mut buf) {
                        Ok(0) | Err(_) => break,
                        Ok(n) => n,
                    };
                    dec.feed(&buf[..n]);
                    while let Ok(Some(f)) = dec.next_frame() {
                        match f.ty {
                            ty::HELLO => {
                                let welcome = serde_json::json!({
                                    "proto": [1, 10],
                                    "daemon": "mock/1.10",
                                    "engine": "direct",
                                    "ns": "idle",
                                    "pid": 1,
                                    "features": ["raw", "state_table", "suspend"],
                                    "max_frame": 65536,
                                    "instance": "inst-idle",
                                    "generation": 1
                                });
                                let _ = s.write_all(&frame::encode_json(ty::WELCOME, 0, &welcome));
                            }
                            ty::REQUEST => {
                                let v: serde_json::Value =
                                    serde_json::from_slice(&f.payload).unwrap();
                                let req = v["req"].as_u64().unwrap_or(0);
                                match v["op"].as_str() {
                                    Some("subscribe") => {
                                        let _ = s.write_all(&frame::encode_json(
                                            ty::REPLY,
                                            0,
                                            &serde_json::json!({
                                                "req": req, "ok": true, "handle": 7,
                                                "role": "attach", "seq": 1, "cols": 80, "rows": 24
                                            }),
                                        ));
                                    }
                                    _ => {
                                        let _ = s.write_all(&frame::encode_json(
                                            ty::REPLY,
                                            0,
                                            &serde_json::json!({"req": req, "ok": true}),
                                        ));
                                    }
                                }
                            }
                            _ => {}
                        }
                    }
                }
                let _ = eof_tx.send(conn_idx);
            }
        });

        let target = Target::socket(&sock_path);
        let hub1 = SessionHub::connect_with(&target, HubOptions::default(), Arc::new(|| {}))
            .expect("connect hub1");
        hub1.client().ping().expect("ping hub1");

        #[cfg(target_os = "linux")]
        {
            use std::sync::Condvar;
            use std::time::Instant;

            fn read_vol_ctxt(tid: u64) -> Option<u64> {
                let status =
                    std::fs::read_to_string(format!("/proc/self/task/{tid}/status")).ok()?;
                status.lines().find_map(|line| {
                    line.strip_prefix("voluntary_ctxt_switches:")?
                        .trim()
                        .parse::<u64>()
                        .ok()
                })
            }

            fn is_sleeping(tid: u64) -> bool {
                let Ok(stat) = std::fs::read_to_string(format!("/proc/self/task/{tid}/stat"))
                else {
                    return false;
                };
                stat.rsplit_once(')')
                    .and_then(|(_, rest)| rest.split_whitespace().next())
                    == Some("S")
            }

            let deadline = Instant::now() + Duration::from_secs(5);
            let tid = loop {
                let tid = hub1.inner.router_tid.load(Ordering::Acquire);
                if tid != 0 && is_sleeping(tid) {
                    break tid;
                }
                assert!(Instant::now() < deadline, "router thread never parked");
                thread::yield_now();
            };
            let quiet_gate = (Mutex::new(false), Condvar::new());
            let before = read_vol_ctxt(tid).expect("read router voluntary_ctxt_switches before");
            let _ = quiet_gate
                .1
                .wait_timeout(quiet_gate.0.lock().unwrap(), Duration::from_millis(250));
            let after = read_vol_ctxt(tid).expect("read router voluntary_ctxt_switches after");
            assert_eq!(after - before, 0);
        }

        drop(hub1);
        assert_eq!(eof_rx.recv_timeout(Duration::from_secs(2)).unwrap(), 0);

        let hub2 = SessionHub::connect_with(&target, HubOptions::default(), Arc::new(|| {}))
            .expect("connect hub2");
        hub2.client().ping().expect("ping hub2");
        hub2.shutdown();
        assert_eq!(eof_rx.recv_timeout(Duration::from_secs(2)).unwrap(), 1);
        if let Some(join) = hub2.inner.router_thread.lock().unwrap().take() {
            join.join().expect("router_thread exited cleanly");
        }
        drop(hub2);

        let hub3 = SessionHub::connect_with(
            &target,
            HubOptions {
                subscribe_mode: SubscribeMode::Raw,
                ..HubOptions::default()
            },
            Arc::new(|| {}),
        )
        .expect("connect hub3");
        let sess = hub3
            .attach_with_role("t1", Role::Attach, None, 0)
            .expect("attach t1");
        drop(hub3);
        assert!(eof_rx.try_recv().is_err());
        drop(sess);
        assert_eq!(eof_rx.recv_timeout(Duration::from_secs(2)).unwrap(), 2);

        let _ = server.join();
    }
}
