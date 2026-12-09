//! The worker's in-flight `agent manage view` reads (local probe, view, per host,
//! per item), the bus and transcript followers, and the bounded child processes they run.

use std::io::Read as _;
use std::process::{Command as Process, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use agent_feed::{
    is_all_slices, item_args, read_host_view_for, read_view_for, view_args_with, DecisionDetail,
    DecisionLine, HostFilter, HostRead, ItemAnswer, ItemKind, ItemRead, LineFollower,
    ManagerAgentCli, Slice, TaskDetail, TaskLine, Utc, View, ViewRead,
};

use super::exec::{child_exited_without_reaping, kill_process_group};
use super::worker::{WorkerMsg, WorkerState};
use super::STOP_READ_JOIN_GRACE;

enum InFlightReadKind {
    LocalProbe,
    Full(ViewRead),
    Host(HostRead),
    Item(ItemRead),
}

pub(super) struct InFlightRead {
    id: u64,
    handle: JoinHandle<()>,
    cancel: Arc<AtomicBool>,
    kind: InFlightReadKind,
}

#[cfg(test)]
impl InFlightRead {
    pub(super) fn is_finished(&self) -> bool {
        self.handle.is_finished()
    }
}

fn kill_and_reap_view_child(child: &mut std::process::Child, pid: u32) {
    kill_process_group(pid);
    let _ = child.kill();
    let _ = child.wait();
}

enum RecvBoundedError {
    Cancelled,
    TimedOut,
}

fn recv_pipe_bounded(
    rx: &std::sync::mpsc::Receiver<String>,
    start: Instant,
    timeout: Duration,
    cancel: &AtomicBool,
    shutdown_cancel: &AtomicBool,
) -> Result<String, RecvBoundedError> {
    loop {
        if cancel.load(Ordering::Relaxed) || shutdown_cancel.load(Ordering::Relaxed) {
            return Err(RecvBoundedError::Cancelled);
        }
        let remaining = timeout.saturating_sub(start.elapsed());
        if remaining.is_zero() {
            return Err(RecvBoundedError::TimedOut);
        }
        match rx.recv_timeout(remaining.min(Duration::from_millis(10))) {
            Ok(text) => return Ok(text),
            Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => return Ok(String::new()),
            Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {}
        }
    }
}

pub(super) fn run_view_process(
    cli: &ManagerAgentCli,
    args: &[String],
    label: &str,
    timeout: Duration,
    cancel: &AtomicBool,
    shutdown_cancel: &AtomicBool,
) -> Result<(bool, String, String), String> {
    let Some(agent) = cli.agent.as_deref() else {
        return Err("no agent binary configured".to_string());
    };
    let mut cmd = Process::new(agent);
    cmd.args(&cli.prefix_args)
        .args(args)
        .env("NO_COLOR", "1")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt as _;
        cmd.process_group(0);
    }
    let mut child = cmd
        .spawn()
        .map_err(|e| format!("couldn't run {}: {e}", agent.display()))?;
    let child_pid = child.id();

    let (out_tx, out_rx) = std::sync::mpsc::channel();
    let (err_tx, err_rx) = std::sync::mpsc::channel();
    let mut stdout_pipe = child.stdout.take().expect("piped stdout");
    let mut stderr_pipe = child.stderr.take().expect("piped stderr");
    let _out_reader = thread::spawn(move || {
        let mut buf = Vec::new();
        let _ = stdout_pipe.read_to_end(&mut buf);
        let _ = out_tx.send(String::from_utf8_lossy(&buf).into_owned());
    });
    let _err_reader = thread::spawn(move || {
        let mut buf = Vec::new();
        let _ = stderr_pipe.read_to_end(&mut buf);
        let _ = err_tx.send(String::from_utf8_lossy(&buf).into_owned());
    });

    let start = Instant::now();
    loop {
        if cancel.load(Ordering::Relaxed) || shutdown_cancel.load(Ordering::Relaxed) {
            kill_and_reap_view_child(&mut child, child_pid);
            return Err(format!("{label} cancelled"));
        }
        #[cfg(unix)]
        let exited = match child_exited_without_reaping(child_pid) {
            Ok(done) => done,
            Err(e) => {
                kill_and_reap_view_child(&mut child, child_pid);
                return Err(format!("{label} wait failed: {e}"));
            }
        };
        #[cfg(not(unix))]
        let mut reaped_status: Option<std::process::ExitStatus> = None;
        #[cfg(not(unix))]
        let exited = match child.try_wait() {
            Ok(Some(status)) => {
                reaped_status = Some(status);
                true
            }
            Ok(None) => false,
            Err(e) => {
                kill_and_reap_view_child(&mut child, child_pid);
                return Err(format!("{label} wait failed: {e}"));
            }
        };
        if exited {
            // On Unix, `child` is still an un-reaped zombie (`WNOWAIT`), keeping `child_pid`
            // and its process group reserved until the pipes finish or the group is killed.
            let stdout = match recv_pipe_bounded(&out_rx, start, timeout, cancel, shutdown_cancel) {
                Ok(s) => s,
                Err(RecvBoundedError::Cancelled) => {
                    kill_and_reap_view_child(&mut child, child_pid);
                    return Err(format!("{label} cancelled"));
                }
                Err(RecvBoundedError::TimedOut) => {
                    kill_and_reap_view_child(&mut child, child_pid);
                    let _ = out_rx.recv_timeout(Duration::from_millis(50));
                    let _ = err_rx.recv_timeout(Duration::from_millis(50));
                    return Err(format!(
                        "{label} timed out after {}ms (stdout held open)",
                        timeout.as_millis()
                    ));
                }
            };
            let stderr = match recv_pipe_bounded(&err_rx, start, timeout, cancel, shutdown_cancel) {
                Ok(s) => s,
                Err(RecvBoundedError::Cancelled) => {
                    kill_and_reap_view_child(&mut child, child_pid);
                    return Err(format!("{label} cancelled"));
                }
                Err(RecvBoundedError::TimedOut) => {
                    kill_and_reap_view_child(&mut child, child_pid);
                    let _ = err_rx.recv_timeout(Duration::from_millis(50));
                    return Err(format!(
                        "{label} timed out after {}ms (stderr held open)",
                        timeout.as_millis()
                    ));
                }
            };
            #[cfg(unix)]
            let status = child
                .wait()
                .map_err(|e| format!("{label} wait failed: {e}"))?;
            #[cfg(not(unix))]
            let status = reaped_status.expect("non-unix exited status");
            return Ok((status.success(), stdout, stderr));
        }
        if start.elapsed() >= timeout {
            kill_and_reap_view_child(&mut child, child_pid);
            return Err(format!("{label} timed out after {}ms", timeout.as_millis()));
        }
        thread::sleep(Duration::from_millis(10));
    }
}

pub(super) struct ViewReadSpec<'a> {
    pub(super) slices: &'a [Slice],
    pub(super) host: Option<&'a str>,
    pub(super) fresh: bool,
    pub(super) departed: bool,
    pub(super) local_only: bool,
}

fn build_view_args(cli: &ManagerAgentCli, spec: &ViewReadSpec<'_>) -> Vec<String> {
    if spec.local_only && spec.host.is_none() {
        let mut args = view_args_with(spec.slices, None, &[], spec.fresh, spec.departed);
        args.push("--local".to_string());
        args
    } else {
        view_args_with(
            spec.slices,
            spec.host,
            &cli.hosts,
            spec.fresh,
            spec.departed,
        )
    }
}

pub(super) fn run_view_bounded(
    cli: &ManagerAgentCli,
    spec: &ViewReadSpec<'_>,
    timeout: Duration,
    cancel: &AtomicBool,
    shutdown_cancel: &AtomicBool,
) -> Result<View, String> {
    if cli.fixture.is_some() {
        let mut fixture_cli = cli.clone();
        fixture_cli.departed = spec.departed;
        return match spec.host {
            Some(h) => read_host_view_for(
                &fixture_cli,
                &HostRead {
                    host: h.to_string(),
                    seq: 0,
                    slices: spec.slices.to_vec(),
                    fresh: spec.fresh,
                    departed: spec.departed,
                },
            ),
            None => read_view_for(
                &fixture_cli,
                &ViewRead {
                    seq: 0,
                    slices: spec.slices.to_vec(),
                    fresh: spec.fresh,
                },
            ),
        };
    }
    let args = build_view_args(cli, spec);
    let (mut ok, mut stdout, mut stderr) =
        run_view_process(cli, &args, "manage view", timeout, cancel, shutdown_cancel)?;
    let unknown_flag = (stderr.contains("unknown flag") || stdout.contains("unknown flag"))
        && !stderr.contains("--hosts")
        && !stdout.contains("--hosts");
    if !ok && unknown_flag && (!is_all_slices(spec.slices) || spec.fresh || spec.departed) {
        let fallback_spec = ViewReadSpec {
            slices: &[],
            host: spec.host,
            fresh: false,
            departed: false,
            local_only: spec.local_only,
        };
        let fallback = build_view_args(cli, &fallback_spec);
        (ok, stdout, stderr) = run_view_process(
            cli,
            &fallback,
            "manage view",
            timeout,
            cancel,
            shutdown_cancel,
        )?;
    }
    if !ok {
        let why = if !stderr.trim().is_empty() {
            stderr.trim()
        } else if !stdout.trim().is_empty() {
            stdout.trim()
        } else {
            "manage view failed"
        };
        return Err(format!("agent {}: {why}", args.join(" ")));
    }
    serde_json::from_str(&stdout).map_err(|e| format!("agent {}: bad JSON: {e}", args.join(" ")))
}

fn run_item_bounded(
    cli: &ManagerAgentCli,
    read: &ItemRead,
    timeout: Duration,
    cancel: &AtomicBool,
    shutdown_cancel: &AtomicBool,
) -> Result<ItemAnswer, String> {
    let args = item_args(read);
    let label = match read.kind {
        ItemKind::Task => "task item read",
        ItemKind::Decision => "decision item read",
    };
    let (ok, stdout, stderr) =
        run_view_process(cli, &args, label, timeout, cancel, shutdown_cancel)?;
    if !ok {
        let why = if !stderr.trim().is_empty() {
            stderr.trim()
        } else if !stdout.trim().is_empty() {
            stdout.trim()
        } else {
            "item show failed"
        };
        return Err(format!("agent {}: {why}", args.join(" ")));
    }
    match read.kind {
        ItemKind::Task => serde_json::from_str::<TaskDetail>(&stdout)
            .map(|d| ItemAnswer::Task(Box::new(d)))
            .map_err(|e| format!("agent {}: bad JSON: {e}", args.join(" "))),
        ItemKind::Decision => serde_json::from_str::<DecisionDetail>(&stdout)
            .map(|d| ItemAnswer::Decision(Box::new(d)))
            .map_err(|e| format!("agent {}: bad JSON: {e}", args.join(" "))),
    }
}

impl WorkerState {
    fn alloc_read_id(&mut self) -> u64 {
        self.next_read_id = self.next_read_id.wrapping_add(1).max(1);
        self.next_read_id
    }

    /// Remove `read_id` from `self.in_flight_reads` and join its thread without lowering
    /// `feed_state.in_flight_reads` yet, so the caller can dispatch any follow-up `ModelEffect`
    /// reads before publishing the final `in_flight_reads` count.
    pub(super) fn take_in_flight_read(&mut self, read_id: u64) {
        if let Some(pos) = self.in_flight_reads.iter().position(|r| r.id == read_id) {
            let read = self.in_flight_reads.swap_remove(pos);
            // The read thread pushed its completion message as its final action before returning,
            // so joining here only waits out OS thread teardown and prevents `in_flight_reads`
            // from staying stuck at >0 when `handle.is_finished()` is still false as the worker
            // wakes and then sleeps on `cvar.wait()`.
            let _ = read.handle.join();
        }
    }

    fn dispatch_item_detail(&mut self, kind: ItemKind, id: &str) {
        if !self.active_want_fleet || self.probing_local_host {
            self.pending_detail_item = Some((kind, id.to_string()));
            return;
        }
        let eff = match kind {
            ItemKind::Task => {
                if self.model.task_details.contains_key(id) {
                    self.pending_detail_item = None;
                    return;
                }
                let line_idx = self.model.task_lines.iter().position(|line| {
                    matches!(line, TaskLine::Item { index } if self.model.view.tasks.get(*index).is_some_and(|t| t.id == id))
                });
                let Some(i) = line_idx else {
                    self.pending_detail_item = Some((kind, id.to_string()));
                    return;
                };
                self.pending_detail_item = None;
                self.model.select_task_line(i)
            }
            ItemKind::Decision => {
                if self.model.decision_details.contains_key(id) {
                    self.pending_detail_item = None;
                    return;
                }
                let line_idx = self.model.decision_lines.iter().position(|line| {
                    matches!(line, DecisionLine::Item { index } if self.model.view.decisions.get(*index).is_some_and(|d| d.id == id))
                });
                let Some(i) = line_idx else {
                    self.pending_detail_item = Some((kind, id.to_string()));
                    return;
                };
                self.pending_detail_item = None;
                self.model.select_decision_line(i)
            }
        };
        self.dispatch_effect(eff);
    }

    pub(super) fn request_item_detail(&mut self, kind: ItemKind, id: &str) {
        self.dispatch_item_detail(kind, id);
        self.sync_reads_state();
    }

    pub(super) fn flush_pending_detail_item(&mut self) {
        if let Some((kind, id)) = self.pending_detail_item.clone() {
            // Caller publishes `snapshot` and syncs `in_flight_reads` + `model_reads_busy`
            // atomically afterwards, so do not flip `model_reads_busy` early here.
            self.dispatch_item_detail(kind, &id);
        }
    }

    pub(super) fn reap_finished_reads(&mut self) {
        let mut remaining = Vec::with_capacity(self.in_flight_reads.len());
        for read in self.in_flight_reads.drain(..) {
            if read.handle.is_finished() {
                let _ = read.handle.join();
            } else {
                remaining.push(read);
            }
        }
        self.in_flight_reads = remaining;
        self.feed_state
            .lock()
            .expect("feed state mutex poisoned")
            .in_flight_reads = self.in_flight_reads.len();
    }

    pub(super) fn join_all_reads_bounded(&mut self, immediate_kill: bool) {
        if self.in_flight_reads.is_empty() {
            return;
        }
        if immediate_kill {
            for r in &self.in_flight_reads {
                r.cancel.store(true, Ordering::Relaxed);
            }
        } else {
            let grace_deadline = Instant::now() + STOP_READ_JOIN_GRACE;
            while Instant::now() < grace_deadline {
                self.reap_finished_reads();
                if self.in_flight_reads.is_empty() {
                    return;
                }
                thread::sleep(Duration::from_millis(5));
            }
            for r in &self.in_flight_reads {
                r.cancel.store(true, Ordering::Relaxed);
            }
        }
        let kill_deadline = Instant::now() + STOP_READ_JOIN_GRACE;
        while Instant::now() < kill_deadline {
            self.reap_finished_reads();
            if self.in_flight_reads.is_empty() {
                return;
            }
            thread::sleep(Duration::from_millis(5));
        }
        // Any remaining read after cancellation is detached so stop/shutdown never hangs,
        // and its marker in `model.reads` is cleared immediately so a subsequent `start_follow`
        // can never freeze behind a detached read.
        for detached in self.in_flight_reads.drain(..) {
            match detached.kind {
                InFlightReadKind::LocalProbe => {}
                InFlightReadKind::Full(read) => {
                    self.detached_read_seqs.insert(read.seq);
                    let _ = self.model.full_read_done(
                        &read,
                        Err("manage view detached".to_string()),
                        Utc::now(),
                    );
                }
                InFlightReadKind::Host(read) => {
                    self.detached_read_seqs.insert(read.seq);
                    let _ = self.model.host_read_done(
                        &read,
                        Err("manage view detached".to_string()),
                        Utc::now(),
                    );
                }
                InFlightReadKind::Item(read) => {
                    self.detached_read_seqs.insert(read.seq);
                    let _ = self.model.item_read_done(
                        &read,
                        Err("item read detached".to_string()),
                        Utc::now(),
                    );
                }
            }
        }
        self.feed_state
            .lock()
            .expect("feed state mutex poisoned")
            .in_flight_reads = 0;
        self.sync_reads_busy();
    }

    pub(super) fn sync_reads_state(&self) {
        let mut state = self.feed_state.lock().expect("feed state mutex poisoned");
        state.in_flight_reads = self.in_flight_reads.len();
        #[cfg(test)]
        {
            state.model_reads_busy = self.model.reads.busy();
        }
    }

    pub(super) fn sync_reads_busy(&self) {
        #[cfg(test)]
        {
            self.feed_state
                .lock()
                .expect("feed state mutex poisoned")
                .model_reads_busy = self.model.reads.busy();
        }
    }

    pub(super) fn stop_transcript_followers(&self) {
        let drained: Vec<Arc<LineFollower>> = self
            .followers
            .lock()
            .expect("agents followers mutex poisoned")
            .drain()
            .map(|(_, f)| f)
            .collect();
        for f in drained {
            f.stop();
        }
    }

    pub(super) fn start_bus_stream(&mut self) -> Result<(), String> {
        let hosts = self.model.follow_hosts();
        self.start_bus_stream_hosts(&hosts)
    }

    pub(super) fn start_bus_stream_hosts(&mut self, hosts: &[String]) -> Result<(), String> {
        let ctrl_line = Arc::clone(&self.control);
        let ctrl_end = Arc::clone(&self.control);
        let res = self.follower.start_follow_hosts(
            &self.manager_cli,
            hosts,
            move |gen, line| {
                let (lock, cvar) = &*ctrl_line;
                let mut ctrl = lock.lock().expect("agents worker control mutex poisoned");
                ctrl.internal.push_back(WorkerMsg::BusLine(gen, line));
                cvar.notify_one();
            },
            move |gen, ended| {
                let (lock, cvar) = &*ctrl_end;
                let mut ctrl = lock.lock().expect("agents worker control mutex poisoned");
                ctrl.internal.push_back(WorkerMsg::BusEnded(gen, ended));
                cvar.notify_one();
            },
        );
        let pid = self.follower.pid();
        self.feed_state
            .lock()
            .expect("feed state mutex poisoned")
            .follower_pid = pid;
        res.map(|_| ())
    }

    pub(super) fn spawn_local_probe(&mut self) {
        let read_id = self.alloc_read_id();
        let cli = self.manager_cli.clone();
        let control = Arc::clone(&self.control);
        let session_gen = self.session_gen;
        let view_fresh_gen = self.view_fresh_gen;
        let work_want_gen = self.work_want_gen;
        let timeout = self.view_read_timeout();
        let cancel = Arc::new(AtomicBool::new(false));
        let cancel_bg = Arc::clone(&cancel);
        let shutdown_bg = Arc::clone(&self.shutdown_cancel);
        let mut slices = vec![Slice::Agents];
        if self.active_want_sessions || self.active_tab_slice == Some(Slice::Sessions) {
            slices.push(Slice::Sessions);
        }
        if matches!(self.opts.host_filter, HostFilter::LocalOnly) {
            if self.active_want_work {
                slices.push(Slice::Tasks);
                slices.push(Slice::Decisions);
            }
            if let Some(tab_slice) = self.active_tab_slice {
                if !slices.contains(&tab_slice) {
                    slices.push(tab_slice);
                }
            }
        }
        let slices_err = slices.clone();
        let spawned = thread::Builder::new()
            .name("wall-agents-local-probe".to_string())
            .spawn(move || {
                let spec = ViewReadSpec {
                    slices: &slices,
                    host: None,
                    fresh: true,
                    departed: cli.departed,
                    local_only: true,
                };
                let result = run_view_bounded(&cli, &spec, timeout, &cancel_bg, &shutdown_bg);
                let (lock, cvar) = &*control;
                let mut ctrl = lock.lock().expect("agents worker control mutex poisoned");
                ctrl.internal.push_back(WorkerMsg::LocalProbeDone {
                    read_id,
                    session_gen,
                    view_fresh_gen,
                    work_want_gen,
                    slices,
                    result,
                });
                drop(ctrl);
                cvar.notify_one();
            });
        match spawned {
            Ok(handle) => {
                self.in_flight_reads.push(InFlightRead {
                    id: read_id,
                    handle,
                    cancel,
                    kind: InFlightReadKind::LocalProbe,
                });
                self.feed_state
                    .lock()
                    .expect("feed state mutex poisoned")
                    .in_flight_reads = self.in_flight_reads.len();
            }
            Err(err) => {
                let (lock, cvar) = &*self.control;
                let mut ctrl = lock.lock().expect("agents worker control mutex poisoned");
                ctrl.internal.push_back(WorkerMsg::LocalProbeDone {
                    read_id,
                    session_gen,
                    view_fresh_gen,
                    work_want_gen,
                    slices: slices_err,
                    result: Err(format!("could not spawn local probe thread: {err}")),
                });
                drop(ctrl);
                cvar.notify_one();
            }
        }
    }

    pub(super) fn spawn_view_read(&mut self, read: ViewRead) {
        let read_id = self.alloc_read_id();
        let cli = self.manager_cli.clone();
        let local_only = self.local_only_view;
        let control = Arc::clone(&self.control);
        let session_gen = self.session_gen;
        let view_fresh_gen = self.view_fresh_gen;
        let work_want_gen = self.work_want_gen;
        let timeout = self.view_read_timeout();
        let cancel = Arc::new(AtomicBool::new(false));
        let cancel_bg = Arc::clone(&cancel);
        let shutdown_bg = Arc::clone(&self.shutdown_cancel);
        let read_for_thread = read.clone();
        #[cfg(test)]
        let post_notify_delay = self.opts.post_read_notify_delay;
        let spawned = thread::Builder::new()
            .name("wall-agents-view-read".to_string())
            .spawn(move || {
                let spec = ViewReadSpec {
                    slices: &read_for_thread.slices,
                    host: None,
                    fresh: read_for_thread.fresh,
                    departed: cli.departed,
                    local_only,
                };
                let result = run_view_bounded(&cli, &spec, timeout, &cancel_bg, &shutdown_bg);
                let (lock, cvar) = &*control;
                let mut ctrl = lock.lock().expect("agents worker control mutex poisoned");
                ctrl.internal.push_back(WorkerMsg::FullReadDone {
                    read_id,
                    session_gen,
                    view_fresh_gen,
                    work_want_gen,
                    read: read_for_thread,
                    result,
                });
                drop(ctrl);
                cvar.notify_one();
                #[cfg(test)]
                if !post_notify_delay.is_zero() {
                    thread::sleep(post_notify_delay);
                }
            });
        match spawned {
            Ok(handle) => {
                self.in_flight_reads.push(InFlightRead {
                    id: read_id,
                    handle,
                    cancel,
                    kind: InFlightReadKind::Full(read),
                });
                self.feed_state
                    .lock()
                    .expect("feed state mutex poisoned")
                    .in_flight_reads = self.in_flight_reads.len();
            }
            Err(err) => {
                let (lock, cvar) = &*self.control;
                let mut ctrl = lock.lock().expect("agents worker control mutex poisoned");
                ctrl.internal.push_back(WorkerMsg::FullReadDone {
                    read_id,
                    session_gen,
                    view_fresh_gen,
                    work_want_gen,
                    read,
                    result: Err(format!("could not spawn view read thread: {err}")),
                });
                drop(ctrl);
                cvar.notify_one();
            }
        }
    }

    pub(super) fn spawn_host_read(&mut self, read: HostRead) {
        let read_id = self.alloc_read_id();
        let cli = self.manager_cli.clone();
        let control = Arc::clone(&self.control);
        let session_gen = self.session_gen;
        let timeout = self.view_read_timeout();
        let cancel = Arc::new(AtomicBool::new(false));
        let cancel_bg = Arc::clone(&cancel);
        let shutdown_bg = Arc::clone(&self.shutdown_cancel);
        let read_for_thread = read.clone();
        let spawned = thread::Builder::new()
            .name("wall-agents-host-read".to_string())
            .spawn(move || {
                let spec = ViewReadSpec {
                    slices: &read_for_thread.slices,
                    host: Some(read_for_thread.host.as_str()),
                    fresh: read_for_thread.fresh,
                    departed: cli.departed && read_for_thread.departed,
                    local_only: false,
                };
                let result = run_view_bounded(&cli, &spec, timeout, &cancel_bg, &shutdown_bg);
                let (lock, cvar) = &*control;
                let mut ctrl = lock.lock().expect("agents worker control mutex poisoned");
                ctrl.internal.push_back(WorkerMsg::HostReadDone {
                    read_id,
                    session_gen,
                    read: read_for_thread,
                    result,
                });
                drop(ctrl);
                cvar.notify_one();
            });
        match spawned {
            Ok(handle) => {
                self.in_flight_reads.push(InFlightRead {
                    id: read_id,
                    handle,
                    cancel,
                    kind: InFlightReadKind::Host(read),
                });
                self.feed_state
                    .lock()
                    .expect("feed state mutex poisoned")
                    .in_flight_reads = self.in_flight_reads.len();
            }
            Err(err) => {
                let (lock, cvar) = &*self.control;
                let mut ctrl = lock.lock().expect("agents worker control mutex poisoned");
                ctrl.internal.push_back(WorkerMsg::HostReadDone {
                    read_id,
                    session_gen,
                    read,
                    result: Err(format!("could not spawn host read thread: {err}")),
                });
                drop(ctrl);
                cvar.notify_one();
            }
        }
    }

    pub(super) fn spawn_item_read(&mut self, read: ItemRead) {
        let read_id = self.alloc_read_id();
        let cli = self.manager_cli.clone();
        let control = Arc::clone(&self.control);
        let session_gen = self.session_gen;
        let timeout = self.view_read_timeout();
        let cancel = Arc::new(AtomicBool::new(false));
        let cancel_bg = Arc::clone(&cancel);
        let shutdown_bg = Arc::clone(&self.shutdown_cancel);
        let read_for_thread = read.clone();
        let spawned = thread::Builder::new()
            .name("wall-agents-item-read".to_string())
            .spawn(move || {
                let result =
                    run_item_bounded(&cli, &read_for_thread, timeout, &cancel_bg, &shutdown_bg);
                let (lock, cvar) = &*control;
                let mut ctrl = lock.lock().expect("agents worker control mutex poisoned");
                ctrl.internal.push_back(WorkerMsg::ItemReadDone {
                    read_id,
                    session_gen,
                    read: read_for_thread,
                    result,
                });
                drop(ctrl);
                cvar.notify_one();
            });
        match spawned {
            Ok(handle) => {
                self.in_flight_reads.push(InFlightRead {
                    id: read_id,
                    handle,
                    cancel,
                    kind: InFlightReadKind::Item(read),
                });
                self.feed_state
                    .lock()
                    .expect("feed state mutex poisoned")
                    .in_flight_reads = self.in_flight_reads.len();
            }
            Err(err) => {
                let (lock, cvar) = &*self.control;
                let mut ctrl = lock.lock().expect("agents worker control mutex poisoned");
                ctrl.internal.push_back(WorkerMsg::ItemReadDone {
                    read_id,
                    session_gen,
                    read,
                    result: Err(format!("could not spawn item read thread: {err}")),
                });
                drop(ctrl);
                cvar.notify_one();
            }
        }
    }
}
