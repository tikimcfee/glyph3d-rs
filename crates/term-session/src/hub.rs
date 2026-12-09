//! Namespace connection hub: owns `termd-client`, routes per-terminal frames onto dedicated
//! session threads, tracks daemon restarts/disconnects, and spawns/adopts/kills terminals.

use crate::coalesce::CoalescePolicy;
use crate::inbox::SessionInbox;
use crate::session::{run_async_cmd_worker, AsyncCmd, AsyncCmdQueue, CachedLease, TerminalSession};
use glyph_vt::Theme;
use std::collections::{BTreeMap, HashMap, VecDeque};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use termd_client::{
    Colors, ConnectOptions, Create, Error, Event, Flow, IfExists, RemoteTermInfo, Role, Subscribe,
    Subscription, Target, TermInfo, Termd, TermdHandle, Welcome,
};
use wall_core::conn::{PanelConnState, ReconnectReason};

/// Current lifecycle state of the underlying `g3d-termd` connection.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum DaemonState {
    /// Connected to a live brain (`restarted` becomes `true` once at least one restart was ridden).
    Connected {
        instance: Option<String>,
        generation: Option<u64>,
        restarted: bool,
    },
    /// Socket dropped recoverably (`ERROR restart` or bare EOF); dialing the holder directly.
    Reconnecting {
        planned: bool,
        code: Option<String>,
        reason: String,
    },
    /// Daemon connection ended permanently (namespace stopped, `brain_failed`, instance replaced,
    /// or no holder listening).
    Gone {
        restart: bool,
        code: Option<String>,
        message: String,
    },
}

/// Connection-level events reported to the host via [`SessionHub::poll_daemon_events`].
#[derive(Clone, Debug, PartialEq)]
pub enum DaemonEvent {
    /// Connection dropped recoverably and the client is dialing the holder directly.
    Reconnecting {
        planned: bool,
        code: Option<String>,
        reason: String,
    },
    /// Client rode a daemon brain restart (`ERROR restart` when `restart` is true, or crash) and
    /// re-subscribed active terminals.
    Reconnected {
        restart: bool,
        instance: Option<String>,
        generation: Option<u64>,
    },
    /// Daemon connection ended permanently without automatic recovery (`code` preserves
    /// structured codes such as `brain_failed`, `exiting`, `unavailable`, `namespace_reset`,
    /// and `holder_lost`).
    Gone {
        restart: bool,
        code: Option<String>,
        message: String,
    },
    /// Pushed status document when `status_follow` is active.
    Status(serde_json::Value),
    /// Requested daemon upgrade failed; previous brain continues serving.
    UpgradeFailed { message: String },
}

/// Configuration for [`SessionHub::open_with`].
#[derive(Clone, Debug)]
pub struct HubOptions {
    pub client_name: String,
    pub connect: ConnectOptions,
    pub theme: Theme,
    pub coalesce: CoalescePolicy,
}

impl Default for HubOptions {
    fn default() -> Self {
        Self {
            client_name: "glyph3d-wall".into(),
            connect: ConnectOptions::default(),
            theme: Theme::default(),
            coalesce: CoalescePolicy::default(),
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
        }
    }
}

struct RoutingTable {
    inboxes: HashMap<u32, Arc<SessionInbox>>,
    /// Frames that arrived between `subscribe`'s `REPLY` and `register_session` on the caller
    /// thread, held briefly so an initial `REPAINT`/`Modes`/`Title` can never be lost on multicore.
    early: HashMap<u32, Vec<Event>>,
    closed_handles: VecDeque<u32>,
    /// In-flight `subscribe`/`create_and_subscribe` RPCs whose handles have not yet been
    /// registered in `inboxes`. While `> 0`, frames for handles in `closed_handles` are stashed
    /// in `early` rather than dropped, because `g3d-termd` can reuse a recently unsubscribed
    /// handle and stream its initial `REPAINT` before `register_session` runs.
    pending_subscribes: usize,
}

impl RoutingTable {
    /// Registers `inbox` for `handle`, first handing it the frames stashed for that handle, in
    /// order. The replay never waits for room: it runs under the routing lock before the
    /// session thread exists, so nothing could make room ([`SessionInbox::push_unbounded`]).
    fn install(&mut self, handle: u32, inbox: Arc<SessionInbox>) {
        self.closed_handles.retain(|&h| h != handle);
        if let Some(stashed) = self.early.remove(&handle) {
            for ev in stashed {
                let _ = inbox.push_unbounded(ev);
            }
        }
        self.inboxes.insert(handle, inbox);
    }

    fn prune_closed_early(&mut self) {
        if self.pending_subscribes == 0 {
            let closed = &self.closed_handles;
            self.early.retain(|h, _| !closed.contains(h));
        }
    }
}

struct PendingSubscribeGuard<'a> {
    inner: &'a HubInner,
    armed: bool,
}

impl PendingSubscribeGuard<'_> {
    fn finish(mut self, handle: u32, inbox: Arc<SessionInbox>) {
        self.armed = false;
        let mut table = self.inner.routing.lock().expect("routing mutex poisoned");
        table.install(handle, inbox);
        table.pending_subscribes = table.pending_subscribes.saturating_sub(1);
        table.prune_closed_early();
    }
}

impl Drop for PendingSubscribeGuard<'_> {
    fn drop(&mut self) {
        if !self.armed {
            return;
        }
        let mut table = self.inner.routing.lock().expect("routing mutex poisoned");
        table.pending_subscribes = table.pending_subscribes.saturating_sub(1);
        table.prune_closed_early();
    }
}

/// Structural fields of `g3d-termd`'s pushed `Event::Status` document whose change should wake
/// the window even while the Status panel is closed. Volatile telemetry (`at`, `out_bps`,
/// `daemon.brain.rss`, `daemon.snapshots`, `saved_seq`) is excluded so an idle wall is not woken
/// once per second while `out_bps` decays or RSS fluctuates.
#[derive(Clone, Debug, PartialEq, Eq)]
struct StatusWakeSig {
    daemon_exiting: bool,
    daemon_version: Option<String>,
    daemon_instance: Option<String>,
    errors: Vec<String>,
    terminals: Vec<TerminalStatusSig>,
}

#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
struct TerminalStatusSig {
    id: String,
    exited: bool,
    scrollback_rows: u64,
    title: String,
    pwd: String,
    cwd: String,
    alt: bool,
}

fn status_wake_sig(doc: &serde_json::Value) -> StatusWakeSig {
    let daemon = doc.get("daemon");
    let daemon_exiting = daemon
        .and_then(|d| d.get("exiting"))
        .and_then(serde_json::Value::as_bool)
        .unwrap_or(false);
    let daemon_version = daemon
        .and_then(|d| d.get("version"))
        .and_then(serde_json::Value::as_str)
        .map(str::to_owned);
    let daemon_instance = daemon
        .and_then(|d| d.get("instance"))
        .and_then(serde_json::Value::as_str)
        .map(str::to_owned);
    let errors = doc
        .get("errors")
        .and_then(serde_json::Value::as_array)
        .map(|arr| arr.iter().map(serde_json::Value::to_string).collect())
        .unwrap_or_default();
    let mut terminals: Vec<TerminalStatusSig> = doc
        .get("terminals")
        .and_then(serde_json::Value::as_array)
        .map(|arr| {
            arr.iter()
                .map(|t| TerminalStatusSig {
                    id: t
                        .get("id")
                        .and_then(serde_json::Value::as_str)
                        .unwrap_or_default()
                        .to_owned(),
                    exited: t.get("exit").is_some_and(|e| !e.is_null()),
                    scrollback_rows: t
                        .get("scrollback_rows")
                        .and_then(serde_json::Value::as_u64)
                        .unwrap_or(0),
                    title: t
                        .get("title")
                        .and_then(serde_json::Value::as_str)
                        .unwrap_or_default()
                        .to_owned(),
                    pwd: t
                        .get("pwd")
                        .and_then(serde_json::Value::as_str)
                        .unwrap_or_default()
                        .to_owned(),
                    cwd: t
                        .get("cwd")
                        .and_then(serde_json::Value::as_str)
                        .unwrap_or_default()
                        .to_owned(),
                    alt: t
                        .get("alt")
                        .and_then(serde_json::Value::as_bool)
                        .unwrap_or(false),
                })
                .collect()
        })
        .unwrap_or_default();
    terminals.sort();
    StatusWakeSig {
        daemon_exiting,
        daemon_version,
        daemon_instance,
        errors,
        terminals,
    }
}

struct DaemonTracking {
    state: DaemonState,
    events: VecDeque<DaemonEvent>,
    last_status_sig: Option<StatusWakeSig>,
}

pub(crate) struct HubInner {
    termd_handle: TermdHandle,
    routing: Mutex<RoutingTable>,
    daemon: Mutex<DaemonTracking>,
    async_queue: Arc<AsyncCmdQueue>,
    async_worker: Mutex<Option<JoinHandle<()>>>,
    router_thread: Mutex<Option<JoinHandle<()>>>,
    #[cfg(all(test, target_os = "linux"))]
    router_tid: std::sync::atomic::AtomicU64,
    closing: AtomicBool,
    status_wake_all: AtomicBool,
    theme: Mutex<Theme>,
    options: HubOptions,
    wake: Arc<dyn Fn() + Send + Sync>,
}

impl Drop for HubInner {
    fn drop(&mut self) {
        self.closing.store(true, Ordering::Release);
        self.async_queue.close();
        {
            let table = self.routing.lock().expect("routing mutex poisoned");
            for inbox in table.inboxes.values() {
                inbox.close();
            }
        }
        // Shut down the underlying `termd-client` socket so its reader thread exits immediately,
        // dropping the event sender and unblocking `router_thread`'s blocking `recv()` with zero
        // polling or timers.
        self.termd_handle.close();
        if let Ok(mut router) = self.router_thread.lock() {
            if let Some(join) = router.take() {
                if join.thread().id() != thread::current().id() {
                    let _ = join.join();
                }
            }
        }
        if let Ok(mut worker) = self.async_worker.lock() {
            if let Some(join) = worker.take() {
                if join.thread().id() != thread::current().id() {
                    let _ = join.join();
                }
            }
        }
    }
}

impl HubInner {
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
        self.theme.lock().expect("theme mutex poisoned").clone()
    }

    pub(crate) fn set_theme(&self, theme: Theme) {
        *self.theme.lock().expect("theme mutex poisoned") = theme;
    }

    pub(crate) fn send_async(&self, cmd: AsyncCmd) {
        self.async_queue.push(cmd);
    }

    fn begin_subscribe(&self) -> PendingSubscribeGuard<'_> {
        let mut table = self.routing.lock().expect("routing mutex poisoned");
        table.pending_subscribes += 1;
        PendingSubscribeGuard {
            inner: self,
            armed: true,
        }
    }

    pub(crate) fn unregister_session(&self, handle: u32) {
        let mut table = self.routing.lock().expect("routing mutex poisoned");
        table.inboxes.remove(&handle);
        table.early.remove(&handle);
        if table.closed_handles.len() >= 128 {
            table.closed_handles.pop_front();
        }
        table.closed_handles.push_back(handle);
    }
}

/// Shared connection to one `g3d-termd` namespace (or socket) that spawns, adopts, and routes
/// frames to per-terminal [`TerminalSession`] worker threads.
///
/// Cloning `SessionHub` shares the same underlying connection (`Arc`), and every
/// [`TerminalSession`] keeps the hub alive until the last session is dropped.
#[derive(Clone)]
pub struct SessionHub {
    inner: Arc<HubInner>,
}

impl SessionHub {
    /// Connects to `target` (starting `g3d-termd --daemon` if nothing listens) with default
    /// [`HubOptions`]. `wake` is called whenever a session publishes a coalesced screen update or
    /// a daemon lifecycle event arrives.
    pub fn open(target: &Target, wake: Arc<dyn Fn() + Send + Sync>) -> Result<Self, Error> {
        Self::open_with(target, HubOptions::default(), wake)
    }

    /// Connects to `target` (starting `g3d-termd --daemon` if nothing listens) with custom
    /// [`HubOptions`].
    pub fn open_with(
        target: &Target,
        options: HubOptions,
        wake: Arc<dyn Fn() + Send + Sync>,
    ) -> Result<Self, Error> {
        // `termd-client`'s raw per-frame wake is intentionally a no-op here: our router thread
        // blocks directly on `termd.events().recv()` and only coalesced session publishes or
        // daemon-level transitions invoke the host's `wake`, preventing RunLoop wakeup floods.
        let termd = Termd::connect_or_start_with(
            target,
            &options.client_name,
            options.connect.clone(),
            Box::new(|| {}),
        )?;
        Self::from_termd(termd, options, wake)
    }

    /// Connects to an already-running daemon without starting one.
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

        let inner = Arc::new(HubInner {
            termd_handle,
            routing: Mutex::new(RoutingTable {
                inboxes: HashMap::new(),
                early: HashMap::new(),
                closed_handles: VecDeque::with_capacity(128),
                pending_subscribes: 0,
            }),
            daemon: Mutex::new(DaemonTracking {
                state: DaemonState::Connected {
                    instance: welcome.instance.clone(),
                    generation: welcome.generation,
                    restarted: false,
                },
                events: VecDeque::new(),
                last_status_sig: None,
            }),
            async_queue,
            async_worker: Mutex::new(Some(async_worker)),
            router_thread: Mutex::new(None),
            #[cfg(all(test, target_os = "linux"))]
            router_tid: std::sync::atomic::AtomicU64::new(0),
            closing: AtomicBool::new(false),
            status_wake_all: AtomicBool::new(false),
            theme: Mutex::new(options.theme.clone()),
            options,
            wake,
        });

        let weak_inner = Arc::downgrade(&inner);
        let router = thread::Builder::new()
            .name("term-session-router".into())
            .spawn(move || router_loop(termd, weak_inner))
            .map_err(Error::Io)?;
        *inner
            .router_thread
            .lock()
            .expect("router_thread mutex poisoned") = Some(router);

        Ok(Self { inner })
    }

    /// Underlying `termd-client` request handle (e.g. for `upgrade` or custom RPCs).
    pub fn client(&self) -> TermdHandle {
        self.inner.termd_handle()
    }

    /// Cheap internal handle clone for background remote subscribe workers.
    pub(crate) fn clone_handle(&self) -> Self {
        Self {
            inner: Arc::clone(&self.inner),
        }
    }

    /// Closes the underlying `termd` connection immediately, waking any in-flight RPCs on
    /// background workers with [`Error::Closed`] without waiting for every `Arc<HubInner>` clone
    /// to drop first.
    pub(crate) fn shutdown(&self) {
        self.inner.closing.store(true, Ordering::Release);
        self.inner.async_queue.close();
        if let Ok(table) = self.inner.routing.lock() {
            for inbox in table.inboxes.values() {
                inbox.close();
            }
        }
        self.inner.termd_handle.close();
    }

    /// Current default [`Theme`] used for newly spawned or adopted terminals.
    pub fn theme(&self) -> Theme {
        self.inner.current_theme()
    }

    /// Updates the default [`Theme`] applied to newly spawned or adopted terminals.
    pub fn set_theme(&self, theme: Theme) {
        self.inner.set_theme(theme);
    }

    /// Latest `WELCOME` handshake from `g3d-termd`.
    pub fn welcome(&self) -> Welcome {
        self.inner.termd_handle().welcome()
    }

    /// Current daemon connection state (`Connected` or `Gone`).
    pub fn daemon_state(&self) -> DaemonState {
        self.inner
            .daemon
            .lock()
            .expect("daemon mutex poisoned")
            .state
            .clone()
    }

    /// Drains daemon-level events (`Reconnected`, `Gone`, `Status`, `UpgradeFailed`) in order.
    pub fn poll_daemon_events(&self) -> Vec<DaemonEvent> {
        let mut guard = self.inner.daemon.lock().expect("daemon mutex poisoned");
        guard.events.drain(..).collect()
    }

    /// Lists all live terminals in the connected namespace.
    pub fn list(&self) -> Result<Vec<TermInfo>, Error> {
        self.inner.termd_handle().list()
    }

    /// Lists terminals in remote `(host, ns)` through a multiplexed bridge.
    pub fn list_remote(&self, host: &str, ns: &str) -> Result<Vec<RemoteTermInfo>, Error> {
        self.inner.termd_handle().list_remote(host, ns)
    }

    /// Subscribes to existing terminal `id` as [`Role::Own`] (optionally resizing to `size`) and
    /// starts its dedicated session thread.
    pub fn attach_owner(
        &self,
        id: &str,
        size: Option<(u16, u16)>,
    ) -> Result<TerminalSession, Error> {
        self.attach_with_role(id, Role::Own, size, 0)
    }

    /// Subscribes to existing terminal `id` with `role`, optional owner `size`, and `history_rows`.
    pub fn attach_with_role(
        &self,
        id: &str,
        role: Role,
        size: Option<(u16, u16)>,
        history_rows: u32,
    ) -> Result<TerminalSession, Error> {
        self.attach_with_options(&Subscribe {
            history_rows: (history_rows > 0).then_some(history_rows),
            cols: size.map(|pair| pair.0),
            rows: size.map(|pair| pair.1),
            ..Subscribe::raw(id, role)
        })
    }

    /// Subscribes to existing terminal `opts.id` with explicit [`Subscribe`] options (such as
    /// [`Role::Own`] paired with [`Flow::Lossy`] for cross-namespace agent views).
    pub fn attach_with_options(&self, opts: &Subscribe) -> Result<TerminalSession, Error> {
        let pending = self.inner.begin_subscribe();
        let sub = self.inner.termd_handle().subscribe_with(opts)?;
        self.start_subscribed_session(&opts.id, sub, pending)
    }

    fn start_subscribed_session(
        &self,
        id: &str,
        sub: Subscription,
        pending: PendingSubscribeGuard<'_>,
    ) -> Result<TerminalSession, Error> {
        let inbox = Arc::new(SessionInbox::new(
            self.inner.options.coalesce.inbox_max_bytes,
        ));
        pending.finish(sub.handle, Arc::clone(&inbox));
        let (cols, rows, initial_conn_state) = if sub.cols > 0 && sub.rows > 0 {
            let welcome = self.inner.termd_handle().welcome();
            let instance = sub.instance.or(welcome.instance).unwrap_or_default();
            let generation = sub.generation.or(welcome.generation).unwrap_or(0);
            (
                sub.cols,
                sub.rows,
                PanelConnState::Live {
                    instance,
                    generation,
                },
            )
        } else {
            // Mux subscribe while the remote host is offline omits cols/rows; start blank in
            // `Reconnecting(HostOffline)` with a safe placeholder grid until `EVENT link` + `REPAINT`.
            let host = wall_core::conn::remote_terminal_host(id).map(str::to_owned);
            (
                80,
                24,
                PanelConnState::Reconnecting {
                    reason: ReconnectReason::HostOffline,
                    host,
                },
            )
        };
        let initial_transient = sub.role == Role::Own && sub.transient.unwrap_or(false);
        let initial_lease = if initial_transient {
            let gen = match &initial_conn_state {
                PanelConnState::Live { generation, .. } => *generation,
                _ => sub.generation.unwrap_or(0),
            };
            sub.lease.map(|lease| CachedLease {
                generation: gen,
                lease,
                size: (sub.cols > 0 && sub.rows > 0).then_some((sub.cols, sub.rows)),
            })
        } else {
            None
        };
        match TerminalSession::spawn_worker(
            Arc::clone(&self.inner),
            id.to_owned(),
            sub.handle,
            sub.role,
            initial_transient,
            initial_lease,
            cols,
            rows,
            initial_conn_state,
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
    /// socket write so startup `BEL`/mode/title events are caught without a client RTT gap, and
    /// returns its running [`TerminalSession`].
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
        };
        let sub_req = Subscribe::raw(&opts.id, Role::Own);
        let pending = self.inner.begin_subscribe();
        let (created, sub) = self
            .inner
            .termd_handle()
            .create_and_subscribe(&create_req, &sub_req)?;
        let _ = Flow::Lossy;
        self.start_subscribed_session(&created.id, sub, pending)
    }

    /// Lists all live terminals in the namespace (sorted by `id`) and attaches to each as its
    /// size owner; if the namespace holds none, spawns shell `"t1"` at `(default_cols, default_rows)`.
    pub fn adopt_or_spawn_initial(
        &self,
        default_cols: u16,
        default_rows: u16,
    ) -> Result<Vec<TerminalSession>, Error> {
        let mut ids: Vec<String> = self.list()?.into_iter().map(|info| info.id).collect();
        if ids.is_empty() {
            return Ok(vec![self.spawn(&SpawnOptions::shell(
                "t1",
                default_cols,
                default_rows,
            ))?]);
        }
        ids.sort();
        let mut sessions = Vec::with_capacity(ids.len());
        for id in ids {
            sessions.push(self.attach_owner(&id, None)?);
        }
        Ok(sessions)
    }

    /// Kills terminal `id` in `g3d-termd` synchronously.
    pub fn kill(&self, id: &str) -> Result<(), Error> {
        self.inner.termd_handle().kill(id)
    }

    /// Queues a `kill` request for terminal `id` on the background IO thread so a slow process
    /// shutdown (`kill_grace`) never stalls the window thread.
    pub fn send_kill(&self, id: &str) {
        self.inner.send_async(AsyncCmd::Kill { id: id.to_owned() });
    }

    /// Fetches the daemon status document once.
    pub fn status(&self) -> Result<serde_json::Value, Error> {
        self.inner.termd_handle().status()
    }

    /// Controls whether every pushed `Event::Status` wakes the host (e.g. while a live Status
    /// panel is open showing `out_bps` and RSS), or only structural status changes (terminal
    /// list, exit, scrollback, title/pwd/cwd, errors, exiting).
    pub fn set_status_wake_all(&self, wake_all: bool) {
        self.inner
            .status_wake_all
            .store(wake_all, Ordering::Release);
    }

    /// Enables pushed [`DaemonEvent::Status`] updates at `interval_ms`.
    pub fn status_follow(&self, interval_ms: Option<u64>) -> Result<u64, Error> {
        self.inner.termd_handle().status_follow(interval_ms)
    }

    /// Stops pushed [`DaemonEvent::Status`] updates.
    pub fn status_unfollow(&self) -> Result<(), Error> {
        self.inner.termd_handle().status_unfollow()
    }

    /// Kills every terminal in the namespace and stops the daemon.
    pub fn stop(&self) -> Result<(), Error> {
        self.inner.termd_handle().stop()
    }

    /// Sends an immediate link health `probe` on a mux bridge connection synchronously.
    pub fn probe(&self, reason: Option<&str>) -> Result<(), Error> {
        self.inner.termd_handle().probe(reason)
    }

    /// Queues an immediate stream-0 `probe` on the background IO thread (never blocking the
    /// window event loop).
    pub fn send_probe(&self, reason: Option<&str>) {
        self.inner.send_async(AsyncCmd::Probe {
            reason: reason.map(str::to_owned),
        });
    }

    /// Aborts any in-flight reconnect dial (`dial_for_reconnect`) blocked waiting on a silent
    /// holder so the client immediately dials the socket fresh. No-op when currently connected.
    pub fn redial(&self) -> bool {
        self.inner.termd_handle().redial()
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

    // Block in kernel `recv()` with zero polling or timers. When the last strong `Arc<HubInner>`
    // drops (or `SessionHub::shutdown` runs), `HubInner` calls `termd_handle.close()`, shutting
    // down the socket so `termd-client`'s reader thread exits immediately and drops `events_tx`,
    // waking this `recv()` with `Err(RecvError)`.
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
                let mut guard = inner.daemon.lock().expect("daemon mutex poisoned");
                if matches!(guard.state, DaemonState::Gone { .. }) {
                    false
                } else {
                    let msg = "daemon stopped".to_string();
                    guard.state = DaemonState::Gone {
                        restart: false,
                        code: None,
                        message: msg.clone(),
                    };
                    guard.events.push_back(DaemonEvent::Gone {
                        restart: false,
                        code: None,
                        message: msg,
                    });
                    true
                }
            };
            if notify {
                let table = inner.routing.lock().expect("routing mutex poisoned");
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
        Event::Output { handle, .. }
        | Event::Repaint { handle, .. }
        | Event::Size { handle, .. }
        | Event::Title { handle, .. }
        | Event::Modes { handle, .. }
        | Event::Bell { handle }
        | Event::Pwd { handle, .. }
        | Event::Role { handle, .. }
        | Event::Owner { handle, .. }
        | Event::Writer { handle, .. }
        | Event::Lagged { handle, .. }
        | Event::Exit { handle, .. }
        | Event::Closed { handle }
        | Event::TermError { handle, .. }
        | Event::Link { handle, .. } => *handle,
        Event::Reconnecting {
            planned,
            code,
            reason,
        } => {
            {
                let mut guard = inner.daemon.lock().expect("daemon mutex poisoned");
                guard.state = DaemonState::Reconnecting {
                    planned: *planned,
                    code: code.clone(),
                    reason: reason.clone(),
                };
                guard.events.push_back(DaemonEvent::Reconnecting {
                    planned: *planned,
                    code: code.clone(),
                    reason: reason.clone(),
                });
            }
            {
                let table = inner.routing.lock().expect("routing mutex poisoned");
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
                let mut guard = inner.daemon.lock().expect("daemon mutex poisoned");
                guard.state = DaemonState::Connected {
                    instance: instance.clone(),
                    generation: *generation,
                    restarted: true,
                };
                guard.events.push_back(DaemonEvent::Reconnected {
                    restart: *restart,
                    instance: instance.clone(),
                    generation: *generation,
                });
            }
            {
                let table = inner.routing.lock().expect("routing mutex poisoned");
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
                let mut guard = inner.daemon.lock().expect("daemon mutex poisoned");
                guard.state = DaemonState::Gone {
                    restart: *restart,
                    code: code.clone(),
                    message: message.clone(),
                };
                guard.events.push_back(DaemonEvent::Gone {
                    restart: *restart,
                    code: code.clone(),
                    message: message.clone(),
                });
            }
            {
                let table = inner.routing.lock().expect("routing mutex poisoned");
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
        Event::Status(doc) => {
            let sig = status_wake_sig(doc);
            let should_wake = {
                let mut guard = inner.daemon.lock().expect("daemon mutex poisoned");
                // Coalesce queued status snapshots so a sleeping host never accumulates stale docs.
                if let Some(existing) = guard
                    .events
                    .iter_mut()
                    .rev()
                    .find(|e| matches!(e, DaemonEvent::Status(_)))
                {
                    *existing = DaemonEvent::Status(doc.clone());
                } else {
                    guard.events.push_back(DaemonEvent::Status(doc.clone()));
                }
                let changed = guard.last_status_sig.as_ref() != Some(&sig);
                guard.last_status_sig = Some(sig);
                changed || inner.status_wake_all.load(Ordering::Acquire)
            };
            if should_wake {
                (inner.wake)();
            }
            return;
        }
        Event::UpgradeFailed { message } => {
            {
                let mut guard = inner.daemon.lock().expect("daemon mutex poisoned");
                guard.events.push_back(DaemonEvent::UpgradeFailed {
                    message: message.clone(),
                });
            }
            (inner.wake)();
            return;
        }
    };

    let inbox = {
        let mut table = inner.routing.lock().expect("routing mutex poisoned");
        if let Some(inbox) = table.inboxes.get(&handle) {
            Some(Arc::clone(inbox))
        } else if table.closed_handles.contains(&handle) && table.pending_subscribes == 0 {
            None
        } else {
            if table.early.len() < 64 || table.early.contains_key(&handle) {
                table.early.entry(handle).or_default().push(ev);
            }
            return;
        }
    };

    if let Some(inbox) = inbox {
        let _ = inbox.push(ev);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::mpsc;
    use std::time::Duration;

    #[test]
    fn a_stash_past_the_inbox_bound_installs_without_a_reader() {
        // A flooding terminal's frames stashed between subscribe's reply and registration, more
        // than its inbox holds: installing must hand them all over at once, in order, with no
        // session thread draining (it starts after), instead of waiting under the routing lock.
        let mut table = RoutingTable {
            inboxes: HashMap::new(),
            early: HashMap::new(),
            closed_handles: VecDeque::new(),
            pending_subscribes: 1,
        };
        let frames: Vec<Event> = (0..16u64)
            .map(|seq| Event::Output {
                handle: 7,
                seq,
                bytes: vec![b'y'; 1024],
            })
            .collect();
        table.early.insert(7, frames);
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

    #[test]
    fn status_wake_sig_ignores_volatile_telemetry_and_detects_structural_changes() {
        let base = serde_json::json!({
            "at": 1000,
            "daemon": { "ns": "probe", "version": "1.5", "instance": "abc", "exiting": false, "brain": { "rss": 6_000_000 }, "snapshots": { "bytes": 0 } },
            "errors": [],
            "terminals": [
                { "id": "t1", "scrollback_rows": 10, "title": "zsh", "pwd": "/tmp", "cwd": "/tmp", "alt": false, "out_bps": 444, "saved_seq": 100 }
            ]
        });
        let volatile_only = serde_json::json!({
            "at": 2000,
            "daemon": { "ns": "probe", "version": "1.5", "instance": "abc", "exiting": false, "brain": { "rss": 6_400_000 }, "snapshots": { "bytes": 16384 } },
            "errors": [],
            "terminals": [
                { "id": "t1", "scrollback_rows": 10, "title": "zsh", "pwd": "/tmp", "cwd": "/tmp", "alt": false, "out_bps": 0, "saved_seq": 425 }
            ]
        });
        assert_eq!(status_wake_sig(&base), status_wake_sig(&volatile_only));

        let with_new_term = serde_json::json!({
            "at": 2000,
            "daemon": { "ns": "probe", "version": "1.5", "instance": "abc", "exiting": false },
            "errors": [],
            "terminals": [
                { "id": "t1", "scrollback_rows": 10, "title": "zsh", "pwd": "/tmp", "cwd": "/tmp", "alt": false },
                { "id": "ext2", "scrollback_rows": 0, "title": "", "pwd": "", "cwd": "/tmp", "alt": false }
            ]
        });
        assert_ne!(status_wake_sig(&base), status_wake_sig(&with_new_term));

        let with_scrollback = serde_json::json!({
            "at": 2000,
            "daemon": { "ns": "probe", "version": "1.5", "instance": "abc", "exiting": false },
            "errors": [],
            "terminals": [
                { "id": "t1", "scrollback_rows": 11, "title": "zsh", "pwd": "/tmp", "cwd": "/tmp", "alt": false }
            ]
        });
        assert_ne!(status_wake_sig(&base), status_wake_sig(&with_scrollback));

        let with_error = serde_json::json!({
            "at": 2000,
            "daemon": { "ns": "probe", "version": "1.5", "instance": "abc", "exiting": false },
            "errors": ["holder error"],
            "terminals": [
                { "id": "t1", "scrollback_rows": 10, "title": "zsh", "pwd": "/tmp", "cwd": "/tmp", "alt": false }
            ]
        });
        assert_ne!(status_wake_sig(&base), status_wake_sig(&with_error));
    }

    #[cfg(unix)]
    #[test]
    fn router_thread_has_zero_idle_wakeups_and_exits_promptly_on_drop_and_shutdown() {
        use std::io::{Read, Write};
        use std::os::unix::fs::PermissionsExt;
        use std::os::unix::net::UnixListener;
        use std::path::PathBuf;
        use std::sync::atomic::{AtomicU64, Ordering as AtomicOrdering};
        use std::sync::Condvar;
        use std::time::Instant;
        use termd_client::frame::{self, ty, FrameDecoder};

        struct ScratchDir(PathBuf);
        impl Drop for ScratchDir {
            fn drop(&mut self) {
                let _ = std::fs::remove_dir_all(&self.0);
            }
        }
        static SEQ: AtomicU64 = AtomicU64::new(0);
        // Short `/tmp/...` path so macOS's 104-byte `sun_path` limit never overflows `$TMPDIR`.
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
                                    "proto": [1, 9],
                                    "daemon": "mock/1.9",
                                    "engine": "direct",
                                    "ns": "idle",
                                    "pid": 1,
                                    "features": ["raw"],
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

        // 1. Idle `SessionHub`: zero idle wakeups on `term-session-router`, and `drop(hub)` closes
        //    the socket immediately without waiting on any poll interval.
        let hub1 = SessionHub::connect_with(&target, HubOptions::default(), Arc::new(|| {}))
            .expect("connect hub1");
        hub1.client().ping().expect("ping hub1");

        #[cfg(target_os = "linux")]
        {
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
            // Sample voluntary context switches across a 250 ms quiet window (at 20 Hz polling
            // this would add ~5 switches; event-driven blocking adds 0).
            let quiet_gate = (Mutex::new(false), Condvar::new());
            let before = read_vol_ctxt(tid).expect("read router voluntary_ctxt_switches before");
            let _ = quiet_gate
                .1
                .wait_timeout(quiet_gate.0.lock().unwrap(), Duration::from_millis(250));
            let after = read_vol_ctxt(tid).expect("read router voluntary_ctxt_switches after");
            assert_eq!(
                after - before,
                0,
                "idle term-session-router must perform 0 voluntary context switches (got {})",
                after - before
            );
        }

        drop(hub1);
        assert_eq!(
            eof_rx
                .recv_timeout(Duration::from_secs(2))
                .expect("drop(hub1) should close socket promptly"),
            0
        );

        // 2. Explicit `hub.shutdown()` closes the socket and stops `router_loop` immediately
        //    without synthesizing `DaemonEvent::Gone`.
        let hub2 = SessionHub::connect_with(&target, HubOptions::default(), Arc::new(|| {}))
            .expect("connect hub2");
        hub2.client().ping().expect("ping hub2");
        hub2.shutdown();
        assert_eq!(
            eof_rx
                .recv_timeout(Duration::from_secs(2))
                .expect("hub2.shutdown() should close socket promptly"),
            1
        );
        // Join `router_thread` before polling daemon events so its full post-loop path has run.
        if let Some(join) = hub2.inner.router_thread.lock().unwrap().take() {
            join.join().expect("router_thread exited cleanly");
        }
        assert!(
            hub2.poll_daemon_events().is_empty(),
            "explicit shutdown must not emit spurious DaemonEvent::Gone"
        );
        drop(hub2);

        // 3. Dropping `SessionHub` while a `TerminalSession` lives keeps the connection open until
        //    the last session drops, then closes immediately.
        let hub3 = SessionHub::connect_with(&target, HubOptions::default(), Arc::new(|| {}))
            .expect("connect hub3");
        let sess = hub3
            .attach_with_role("t1", Role::Attach, None, 0)
            .expect("attach t1");
        drop(hub3);
        assert!(
            eof_rx.try_recv().is_err(),
            "socket must stay open while TerminalSession still holds Arc<HubInner>"
        );
        drop(sess);
        assert_eq!(
            eof_rx
                .recv_timeout(Duration::from_secs(2))
                .expect("dropping last TerminalSession should close hub immediately"),
            2
        );

        let _ = server.join();
    }
}
