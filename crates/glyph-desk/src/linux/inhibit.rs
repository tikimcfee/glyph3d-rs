//! Silence-supervised Linux desktop idle/DPMS & suspend inhibitor for active `g3d-desk` sessions.
//!
//! While a remote viewer is actively using `desk://<host>`, the host desktop is in use even if no
//! local HID input occurs. Without an inhibitor, KDE Plasma / PowerDevil locks the screen and puts
//! physical DisplayPort outputs into DPMS sleep — dropping the PipeWire ScreenCast node mid-stream
//! (`Error("no more input formats")`).
//!
//! Because every `g3d-desk` session runs in an ephemeral per-session worker process and receives
//! viewer `Visibility` + remote input events, [`IdleInhibitGuard`] combines:
//! - **Immediate wake & acquire on connect:** synchronously acquires `org.freedesktop.ScreenSaver`
//!   (which also triggers KDE PowerDevil `ChangeScreenSettings` DPMS inhibition via `kwin_wayland`)
//!   and `org.freedesktop.PowerManagement.Inhibit` (suspend) and calls `SimulateUserActivity()`
//!   before opening the portal.
//! - **Silence-supervised release:** releases both cookies (and closes the session D-Bus
//!   connection) after continuous silence across all connected monitors — default 10 min hidden
//!   (`Visibility(false)`) or 30 min visible with zero remote user input — so parked panes still
//!   let monitors sleep and run hardware panel refresh.
//! - **Instant wake on return:** re-acquires cookies and calls `SimulateUserActivity()` off the
//!   input/encode threads as soon as a pane becomes visible again or receives remote input.
//! - **Crash-safe & timeout-bounded cleanup:** every D-Bus call uses a 5 s `method_timeout`, and
//!   `Drop` (or worker exit) guarantees zero lingering cookies.

use std::sync::{Arc, Condvar, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use zbus::blocking::Connection;

use crate::idle_policy::{ActivityObserver, IdleInhibitGrace, MultiMonitorIdlePolicy};

const APP_NAME: &str = "g3d-desk";
/// Bound every D-Bus inhibit/wake/uninhibit call so a frozen desktop power/screensaver daemon can
/// never stall `g3d-desk` startup or worker exit on `Drop`.
const DBUS_INHIBIT_TIMEOUT: Duration = Duration::from_secs(5);

const SCREENSAVER_DEST: &str = "org.freedesktop.ScreenSaver";
const SCREENSAVER_PATH: &str = "/org/freedesktop/ScreenSaver";
const SCREENSAVER_IFACE: &str = "org.freedesktop.ScreenSaver";

const POWER_DEST: &str = "org.freedesktop.PowerManagement.Inhibit";
const POWER_PATH: &str = "/org/freedesktop/PowerManagement/Inhibit";
const POWER_IFACE: &str = "org.freedesktop.PowerManagement.Inhibit";

trait InhibitBackend {
    fn inhibit_screensaver(&self, app: &str, reason: &str) -> Result<u32, String>;
    fn uninhibit_screensaver(&self, cookie: u32) -> Result<(), String>;
    fn simulate_user_activity(&self) -> Result<(), String>;
    fn inhibit_power(&self, app: &str, reason: &str) -> Result<u32, String>;
    fn uninhibit_power(&self, cookie: u32) -> Result<(), String>;
}

struct DbusInhibitBackend {
    conn: Connection,
}

impl DbusInhibitBackend {
    fn connect() -> Result<Self, String> {
        let conn = zbus::blocking::connection::Builder::session()
            .map(|b| b.method_timeout(DBUS_INHIBIT_TIMEOUT))
            .and_then(zbus::blocking::connection::Builder::build)
            .map_err(|e| format!("session D-Bus connect: {e}"))?;
        Ok(Self { conn })
    }

    fn call_inhibit(
        &self,
        dest: &str,
        path: &str,
        iface: &str,
        app: &str,
        reason: &str,
        err_prefix: &str,
    ) -> Result<u32, String> {
        let reply = self
            .conn
            .call_method(Some(dest), path, Some(iface), "Inhibit", &(app, reason))
            .map_err(|e| format!("{err_prefix}: {e}"))?;
        reply
            .body()
            .deserialize::<u32>()
            .map_err(|e| format!("{err_prefix} reply: {e}"))
    }

    fn call_uninhibit(
        &self,
        dest: &str,
        path: &str,
        iface: &str,
        cookie: u32,
        err_prefix: &str,
    ) -> Result<(), String> {
        self.conn
            .call_method(Some(dest), path, Some(iface), "UnInhibit", &(cookie,))
            .map(|_| ())
            .map_err(|e| format!("{err_prefix}: {e}"))
    }
}

impl InhibitBackend for DbusInhibitBackend {
    fn inhibit_screensaver(&self, app: &str, reason: &str) -> Result<u32, String> {
        self.call_inhibit(
            SCREENSAVER_DEST,
            SCREENSAVER_PATH,
            SCREENSAVER_IFACE,
            app,
            reason,
            "ScreenSaver.Inhibit",
        )
    }

    fn uninhibit_screensaver(&self, cookie: u32) -> Result<(), String> {
        self.call_uninhibit(
            SCREENSAVER_DEST,
            SCREENSAVER_PATH,
            SCREENSAVER_IFACE,
            cookie,
            "ScreenSaver.UnInhibit",
        )
    }

    fn simulate_user_activity(&self) -> Result<(), String> {
        self.conn
            .call_method(
                Some(SCREENSAVER_DEST),
                SCREENSAVER_PATH,
                Some(SCREENSAVER_IFACE),
                "SimulateUserActivity",
                &(),
            )
            .map(|_| ())
            .map_err(|e| format!("ScreenSaver.SimulateUserActivity: {e}"))
    }

    fn inhibit_power(&self, app: &str, reason: &str) -> Result<u32, String> {
        self.call_inhibit(
            POWER_DEST,
            POWER_PATH,
            POWER_IFACE,
            app,
            reason,
            "PowerManagement.Inhibit",
        )
    }

    fn uninhibit_power(&self, cookie: u32) -> Result<(), String> {
        self.call_uninhibit(
            POWER_DEST,
            POWER_PATH,
            POWER_IFACE,
            cookie,
            "PowerManagement.UnInhibit",
        )
    }
}

struct IdleInhibitorInner<B: InhibitBackend> {
    backend: B,
    screensaver_cookie: Option<u32>,
    power_cookie: Option<u32>,
}

impl<B: InhibitBackend> IdleInhibitorInner<B> {
    fn acquire(backend: B, reason: &str) -> Self {
        let screensaver_cookie = match backend.inhibit_screensaver(APP_NAME, reason) {
            Ok(cookie) => Some(cookie),
            Err(err) => {
                log::debug!("g3d-desk: ScreenSaver inhibit unavailable ({err})");
                None
            }
        };
        let power_cookie = match backend.inhibit_power(APP_NAME, reason) {
            Ok(cookie) => Some(cookie),
            Err(err) => {
                log::debug!("g3d-desk: PowerManagement inhibit unavailable ({err})");
                None
            }
        };
        let wake_ok = match backend.simulate_user_activity() {
            Ok(()) => true,
            Err(err) => {
                log::debug!("g3d-desk: ScreenSaver SimulateUserActivity unavailable ({err})");
                false
            }
        };
        if screensaver_cookie.is_some() || power_cookie.is_some() || wake_ok {
            log::info!(
                "g3d-desk: acquired desktop idle/DPMS inhibitor (screensaver={screensaver_cookie:?}, power={power_cookie:?}, wake={wake_ok})"
            );
        } else {
            log::debug!("g3d-desk: desktop idle/DPMS inhibition unavailable on this session");
        }
        Self {
            backend,
            screensaver_cookie,
            power_cookie,
        }
    }
}

impl<B: InhibitBackend> Drop for IdleInhibitorInner<B> {
    fn drop(&mut self) {
        if let Some(cookie) = self.screensaver_cookie.take() {
            if let Err(err) = self.backend.uninhibit_screensaver(cookie) {
                log::debug!("g3d-desk: ScreenSaver.UnInhibit({cookie}) failed: {err}");
            }
        }
        if let Some(cookie) = self.power_cookie.take() {
            if let Err(err) = self.backend.uninhibit_power(cookie) {
                log::debug!("g3d-desk: PowerManagement.UnInhibit({cookie}) failed: {err}");
            }
        }
    }
}

struct SupervisorState {
    policy: MultiMonitorIdlePolicy,
    shutdown: bool,
}

struct SupervisorShared {
    state: Mutex<SupervisorState>,
    wake: Condvar,
}

impl ActivityObserver for SupervisorShared {
    fn on_monitor_connected(&self, monitor_idx: usize) {
        self.apply(|p| p.on_monitor_connected(monitor_idx, Instant::now()));
    }

    fn on_monitor_disconnected(&self, monitor_idx: usize) {
        self.apply(|p| p.on_monitor_disconnected(monitor_idx, Instant::now()));
    }

    fn on_visibility(&self, monitor_idx: usize, visible: bool) {
        self.apply(|p| p.on_visibility(monitor_idx, visible, Instant::now()));
    }

    fn on_input(&self, monitor_idx: usize) {
        self.apply(|p| p.on_input(monitor_idx, Instant::now()));
    }
}

impl SupervisorShared {
    fn apply(&self, f: impl FnOnce(&mut MultiMonitorIdlePolicy) -> bool) {
        let should_wake = {
            let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
            f(&mut st.policy)
        };
        if should_wake {
            self.wake.notify_one();
        }
    }
}

/// RAII handle owning the silence-supervised Linux desktop idle/DPMS inhibitor thread.
///
/// Acquires initial cookies synchronously on [`Self::start`] (waking any sleeping monitor before
/// opening the portal), then supervises per-monitor visibility and remote input via
/// [`Self::observer`], releasing cookies after the configured silence grace and cleaning up
/// deterministically on `Drop`.
pub struct IdleInhibitGuard {
    shared: Arc<SupervisorShared>,
    thread: Option<thread::JoinHandle<()>>,
}

impl IdleInhibitGuard {
    /// Synchronously acquire initial best-effort desktop idle/DPMS inhibitions and spawn the
    /// silence-supervision actor thread.
    ///
    /// Never fails the desk session if D-Bus or a desktop service is absent.
    #[must_use]
    pub fn start(reason: &str, grace: IdleInhibitGrace) -> Self {
        Self::start_with_backend(reason, grace, DbusInhibitBackend::connect)
    }

    fn start_with_backend<B, F>(reason: &str, grace: IdleInhibitGrace, make_backend: F) -> Self
    where
        B: InhibitBackend + Send + 'static,
        F: Fn() -> Result<B, String> + Send + 'static,
    {
        let initial_guard = match make_backend() {
            Ok(backend) => Some(IdleInhibitorInner::acquire(backend, reason)),
            Err(err) => {
                log::debug!("g3d-desk: idle/DPMS inhibitor skipped ({err})");
                None
            }
        };

        let shared = Arc::new(SupervisorShared {
            state: Mutex::new(SupervisorState {
                policy: MultiMonitorIdlePolicy::new(grace, Instant::now()),
                shutdown: false,
            }),
            wake: Condvar::new(),
        });

        let bg_shared = Arc::clone(&shared);
        let reason_owned = reason.to_owned();
        let thread = thread::Builder::new()
            .name("g3d-desk-inhibit".to_owned())
            .spawn(move || {
                let mut had_prior_acquire = initial_guard.is_some();
                let mut guard: Option<IdleInhibitorInner<B>> = initial_guard;
                let mut applied_inhibit = true;

                loop {
                    let desired = {
                        let mut st = bg_shared.state.lock().unwrap_or_else(|e| e.into_inner());
                        loop {
                            if st.shutdown {
                                drop(st);
                                drop(guard);
                                return;
                            }
                            let now = Instant::now();
                            let eval = st.policy.evaluate(now);
                            if eval.should_inhibit != applied_inhibit {
                                st.policy.set_inhibited(eval.should_inhibit);
                                break eval.should_inhibit;
                            }
                            match eval.next_deadline {
                                Some(deadline) => {
                                    let rem = deadline.saturating_duration_since(now);
                                    if rem.is_zero() {
                                        continue;
                                    }
                                    let (next_st, _) = bg_shared
                                        .wake
                                        .wait_timeout(st, rem)
                                        .unwrap_or_else(|e| e.into_inner());
                                    st = next_st;
                                }
                                None => {
                                    st = bg_shared.wake.wait(st).unwrap_or_else(|e| e.into_inner());
                                }
                            }
                        }
                    };

                    applied_inhibit = desired;
                    if desired {
                        match make_backend() {
                            Ok(backend) => {
                                had_prior_acquire = true;
                                guard = Some(IdleInhibitorInner::acquire(backend, &reason_owned));
                            }
                            Err(err) => {
                                if had_prior_acquire {
                                    log::warn!(
                                        "g3d-desk: failed re-acquiring desktop idle/DPMS inhibitor ({err})"
                                    );
                                } else {
                                    log::debug!("g3d-desk: idle/DPMS re-acquire skipped ({err})");
                                }
                            }
                        }
                    } else if let Some(held) = guard.take() {
                        log::info!(
                            "g3d-desk: released desktop idle/DPMS inhibitor (silence grace or panes closed)"
                        );
                        drop(held);
                    }
                }
            })
            .ok();

        if thread.is_none() {
            // Spawning failed; the closure (and moved `initial_guard`) has already been dropped so
            // any acquired cookies were released cleanly.
            log::warn!("g3d-desk: failed spawning idle/DPMS inhibitor supervisor thread");
        }

        Self { shared, thread }
    }

    /// Borrow the shared [`ActivityObserver`] passed into monitor sessions.
    #[must_use]
    pub fn observer(&self) -> Arc<dyn ActivityObserver> {
        Arc::clone(&self.shared) as Arc<dyn ActivityObserver>
    }
}

impl Drop for IdleInhibitGuard {
    fn drop(&mut self) {
        self.shared
            .state
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .shutdown = true;
        self.shared.wake.notify_one();
        if let Some(handle) = self.thread.take() {
            let _ = handle.join();
        }
    }
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::{mpsc, Arc, Mutex};

    use super::*;

    #[derive(Default)]
    struct FakeBackendState {
        calls: Vec<String>,
        screensaver_res: Option<Result<u32, String>>,
        power_res: Option<Result<u32, String>>,
        wake_res: Option<Result<(), String>>,
        events_tx: Option<mpsc::Sender<String>>,
    }

    impl FakeBackendState {
        fn record(&mut self, call: String) {
            if let Some(ref tx) = self.events_tx {
                let _ = tx.send(call.clone());
            }
            self.calls.push(call);
        }
    }

    #[derive(Clone)]
    struct FakeBackend(Arc<Mutex<FakeBackendState>>);

    impl InhibitBackend for FakeBackend {
        fn inhibit_screensaver(&self, app: &str, reason: &str) -> Result<u32, String> {
            let mut s = self.0.lock().unwrap();
            s.record(format!("ss:inhibit:{app}:{reason}"));
            s.screensaver_res.clone().unwrap_or(Ok(41))
        }

        fn uninhibit_screensaver(&self, cookie: u32) -> Result<(), String> {
            let mut s = self.0.lock().unwrap();
            s.record(format!("ss:uninhibit:{cookie}"));
            Ok(())
        }

        fn simulate_user_activity(&self) -> Result<(), String> {
            let mut s = self.0.lock().unwrap();
            s.record("ss:wake".to_owned());
            s.wake_res.clone().unwrap_or(Ok(()))
        }

        fn inhibit_power(&self, app: &str, reason: &str) -> Result<u32, String> {
            let mut s = self.0.lock().unwrap();
            s.record(format!("pm:inhibit:{app}:{reason}"));
            s.power_res.clone().unwrap_or(Ok(77))
        }

        fn uninhibit_power(&self, cookie: u32) -> Result<(), String> {
            let mut s = self.0.lock().unwrap();
            s.record(format!("pm:uninhibit:{cookie}"));
            Ok(())
        }
    }

    fn recv_calls(rx: &mpsc::Receiver<String>, count: usize) -> Vec<String> {
        (0..count)
            .map(|_| {
                rx.recv_timeout(Duration::from_secs(2))
                    .expect("expected call")
            })
            .collect()
    }

    #[test]
    fn inhibitor_acquires_wakes_and_releases_both_cookies_on_drop() {
        let state = Arc::new(Mutex::new(FakeBackendState::default()));
        {
            let guard = IdleInhibitorInner::acquire(
                FakeBackend(Arc::clone(&state)),
                "Remote desktop stream (viewer)",
            );
            assert_eq!(guard.screensaver_cookie, Some(41));
            assert_eq!(guard.power_cookie, Some(77));
        }
        assert_eq!(
            state.lock().unwrap().calls,
            vec![
                "ss:inhibit:g3d-desk:Remote desktop stream (viewer)",
                "pm:inhibit:g3d-desk:Remote desktop stream (viewer)",
                "ss:wake",
                "ss:uninhibit:41",
                "pm:uninhibit:77",
            ]
        );
    }

    #[test]
    fn inhibitor_tolerates_partial_service_availability_and_only_releases_acquired_cookies() {
        let state = Arc::new(Mutex::new(FakeBackendState {
            screensaver_res: Ok(9).into(),
            power_res: Some(Err("ServiceUnknown".to_owned())),
            wake_res: Some(Err("NotSupported".to_owned())),
            calls: Vec::new(),
            events_tx: None,
        }));
        {
            let guard = IdleInhibitorInner::acquire(FakeBackend(Arc::clone(&state)), "stream");
            assert_eq!(guard.screensaver_cookie, Some(9));
            assert_eq!(guard.power_cookie, None);
        }
        assert_eq!(
            state.lock().unwrap().calls,
            vec![
                "ss:inhibit:g3d-desk:stream",
                "pm:inhibit:g3d-desk:stream",
                "ss:wake",
                "ss:uninhibit:9",
            ]
        );
    }

    #[test]
    fn supervisor_releases_on_hidden_grace_and_reacquires_on_reveal_and_drops_cleanly() {
        let (tx, rx) = mpsc::channel();
        let state = Arc::new(Mutex::new(FakeBackendState {
            events_tx: Some(tx),
            ..FakeBackendState::default()
        }));
        let state_factory = Arc::clone(&state);

        // `hidden = 0s` exercises immediate event-driven release with zero wall-clock sleeps.
        let guard = IdleInhibitGuard::start_with_backend(
            "stream",
            IdleInhibitGrace::from_secs(0, 600),
            move || Ok(FakeBackend(Arc::clone(&state_factory))),
        );
        let obs = guard.observer();

        // 1. Initial synchronous acquire + wake before portal open.
        assert_eq!(
            recv_calls(&rx, 3),
            vec![
                "ss:inhibit:g3d-desk:stream",
                "pm:inhibit:g3d-desk:stream",
                "ss:wake",
            ]
        );

        // 2. Hiding releases both cookies immediately.
        obs.on_visibility(0, false);
        assert_eq!(
            recv_calls(&rx, 2),
            vec!["ss:uninhibit:41", "pm:uninhibit:77"]
        );

        // 3. Revealing immediately re-acquires both cookies + wakes display.
        obs.on_visibility(0, true);
        assert_eq!(
            recv_calls(&rx, 3),
            vec![
                "ss:inhibit:g3d-desk:stream",
                "pm:inhibit:g3d-desk:stream",
                "ss:wake",
            ]
        );

        // 4. Drop releases held cookies and joins the supervisor thread cleanly.
        drop(guard);
        assert_eq!(
            recv_calls(&rx, 2),
            vec!["ss:uninhibit:41", "pm:uninhibit:77"]
        );
    }

    #[test]
    fn supervisor_releases_after_visible_idle_grace_and_wakes_immediately_on_input() {
        let (tx, rx) = mpsc::channel();
        let state = Arc::new(Mutex::new(FakeBackendState {
            events_tx: Some(tx),
            ..FakeBackendState::default()
        }));
        let state_factory = Arc::clone(&state);

        let guard = IdleInhibitGuard::start_with_backend(
            "stream",
            IdleInhibitGrace {
                hidden: Duration::from_secs(600),
                visible_idle: Some(Duration::from_millis(20)),
            },
            move || Ok(FakeBackend(Arc::clone(&state_factory))),
        );
        let obs = guard.observer();

        // Initial acquire + wake.
        assert_eq!(
            recv_calls(&rx, 3),
            vec![
                "ss:inhibit:g3d-desk:stream",
                "pm:inhibit:g3d-desk:stream",
                "ss:wake",
            ]
        );

        // Visible-idle silence window elapses -> supervisor releases both cookies automatically.
        assert_eq!(
            recv_calls(&rx, 2),
            vec!["ss:uninhibit:41", "pm:uninhibit:77"]
        );

        // Remote user input on the visible pane wakes & re-acquires immediately.
        obs.on_input(0);
        assert_eq!(
            recv_calls(&rx, 3),
            vec![
                "ss:inhibit:g3d-desk:stream",
                "pm:inhibit:g3d-desk:stream",
                "ss:wake",
            ]
        );

        drop(guard);
        assert_eq!(
            recv_calls(&rx, 2),
            vec!["ss:uninhibit:41", "pm:uninhibit:77"]
        );
    }

    #[test]
    fn supervisor_does_not_retry_loop_when_dbus_is_unavailable() {
        let attempts = Arc::new(AtomicUsize::new(0));
        let attempts_c = Arc::clone(&attempts);
        let (tx, rx) = mpsc::channel();

        let guard = IdleInhibitGuard::start_with_backend::<FakeBackend, _>(
            "stream",
            IdleInhibitGrace::from_secs(0, 600),
            move || {
                let n = attempts_c.fetch_add(1, Ordering::SeqCst) + 1;
                let _ = tx.send(n);
                Err("no session bus".to_owned())
            },
        );
        assert_eq!(rx.recv_timeout(Duration::from_secs(2)), Ok(1));

        // Hiding and revealing triggers exactly one re-acquire attempt, never a busy retry loop.
        let obs = guard.observer();
        obs.on_visibility(0, false);
        // Wait until supervisor records release transition before revealing.
        let deadline = Instant::now() + Duration::from_secs(2);
        while Instant::now() < deadline {
            if !guard.shared.state.lock().unwrap().policy.is_inhibited() {
                break;
            }
            thread::yield_now();
        }
        assert!(!guard.shared.state.lock().unwrap().policy.is_inhibited());

        obs.on_visibility(0, true);
        assert_eq!(rx.recv_timeout(Duration::from_secs(2)), Ok(2));
        drop(guard);
        assert_eq!(attempts.load(Ordering::SeqCst), 2);
    }
}
