//! Best-effort Linux desktop idle/DPMS & suspend inhibitor for active `g3d-desk` sessions.
//!
//! While a remote viewer is connected to `desk://<host>`, the host desktop is actively in use even
//! if no local HID input occurs. Without an inhibitor, KDE Plasma / PowerDevil locks the screen
//! and puts physical DisplayPort outputs into DPMS sleep — dropping the PipeWire ScreenCast node
//! mid-stream (`Error("no more input formats")`).
//!
//! Because every `g3d-desk` session runs in an ephemeral per-session worker process, holding a
//! session D-Bus connection for the worker's lifetime guarantees:
//! - **Zero idle impact:** when no viewer is connected, zero inhibitions are held so monitors
//!   sleep and run hardware panel refresh normally.
//! - **Crash-safe cleanup:** dropping the D-Bus connection (or worker exit) automatically releases
//!   both `org.freedesktop.ScreenSaver` and `org.freedesktop.PowerManagement.Inhibit` cookies.
//! - **Wake on connect:** calls `org.freedesktop.ScreenSaver.SimulateUserActivity()` once on
//!   session start so a dimmed or DPMS-cycling display wakes immediately.

use std::time::Duration;

use zbus::blocking::Connection;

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

/// RAII desktop idle/DPMS and suspend inhibitor guard.
///
/// Acquires best-effort inhibitions on `org.freedesktop.ScreenSaver` (which also triggers KDE
/// PowerDevil `ChangeScreenSettings` DPMS inhibition via `kwin_wayland`) and
/// `org.freedesktop.PowerManagement.Inhibit` (suspend), wakes the screen with
/// `SimulateUserActivity`, and releases all held cookies cleanly on `Drop`.
pub struct IdleInhibitor {
    _inner: Option<IdleInhibitorInner<DbusInhibitBackend>>,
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

impl IdleInhibitor {
    /// Acquire best-effort desktop idle/DPMS and suspend inhibitions for an active stream.
    ///
    /// Never fails the desk session if D-Bus or a desktop service is absent.
    #[must_use]
    pub fn acquire(reason: &str) -> Self {
        match DbusInhibitBackend::connect() {
            Ok(backend) => Self {
                _inner: Some(IdleInhibitorInner::acquire(backend, reason)),
            },
            Err(err) => {
                log::debug!("g3d-desk: idle/DPMS inhibitor skipped ({err})");
                Self { _inner: None }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use std::sync::{Arc, Mutex};

    use super::*;

    #[derive(Default)]
    struct FakeBackendState {
        calls: Vec<String>,
        screensaver_res: Option<Result<u32, String>>,
        power_res: Option<Result<u32, String>>,
        wake_res: Option<Result<(), String>>,
    }

    #[derive(Clone)]
    struct FakeBackend(Arc<Mutex<FakeBackendState>>);

    impl InhibitBackend for FakeBackend {
        fn inhibit_screensaver(&self, app: &str, reason: &str) -> Result<u32, String> {
            let mut s = self.0.lock().unwrap();
            s.calls.push(format!("ss:inhibit:{app}:{reason}"));
            s.screensaver_res.clone().unwrap_or(Ok(41))
        }

        fn uninhibit_screensaver(&self, cookie: u32) -> Result<(), String> {
            let mut s = self.0.lock().unwrap();
            s.calls.push(format!("ss:uninhibit:{cookie}"));
            Ok(())
        }

        fn simulate_user_activity(&self) -> Result<(), String> {
            let mut s = self.0.lock().unwrap();
            s.calls.push("ss:wake".to_owned());
            s.wake_res.clone().unwrap_or(Ok(()))
        }

        fn inhibit_power(&self, app: &str, reason: &str) -> Result<u32, String> {
            let mut s = self.0.lock().unwrap();
            s.calls.push(format!("pm:inhibit:{app}:{reason}"));
            s.power_res.clone().unwrap_or(Ok(77))
        }

        fn uninhibit_power(&self, cookie: u32) -> Result<(), String> {
            let mut s = self.0.lock().unwrap();
            s.calls.push(format!("pm:uninhibit:{cookie}"));
            Ok(())
        }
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
}
