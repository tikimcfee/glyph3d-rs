//! `<bus_dir>/data.sock` client for `g3d-desk` (listener registration + snapshot/RT dial).
//!
//! Thin facade over [`agent_dp_wire`]'s hardened `DataSockClient` and `DataSockListener`,
//! inheriting `O_NOFOLLOW` `0700` parent checks, kernel peer-UID verification, single total
//! handshake deadlines, and chunk-safe `SCM_RIGHTS` line reassembly (`A-B2`, `A-B3`, `A-B4`).

use std::fmt;
use std::io::ErrorKind;
use std::os::fd::{OwnedFd, RawFd};
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

pub use agent_dp_wire::{AcceptError, ListenerAcceptNotice};
use agent_dp_wire::{
    DataChannelFraming, DataChannelMode, DataListenParams, DataOpenParams, DataSockClient,
    DataSockError, DataSockListener as WireDataSockListener,
};

/// Default wall-clock deadline for `data.sock` register/open handshakes.
const HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(5);

/// Classified registration failure separating filesystem-waitable `data.sock` absence/refusal
/// from non-filesystem protocol/rejection/timeout failures that require supervised backoff.
#[derive(Debug)]
pub enum RegisterError {
    /// `data.sock` is absent, its parent directory isn't ready yet, or connect returned
    /// `ECONNREFUSED`/`ENOENT`/`EACCES` — wait on `SocketWatcher` for the socket to appear/rebind.
    WaitSocket(String),
    /// `agent-busd` answered and rejected registration (e.g. duplicate listener while an earlier
    /// instance is exiting), timed out, or errored mid-handshake — retry with supervised backoff.
    RetryBackoff(String),
}

impl fmt::Display for RegisterError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::WaitSocket(msg) | Self::RetryBackoff(msg) => f.write_str(msg),
        }
    }
}

fn classify_register_error(err: DataSockError) -> RegisterError {
    let msg = err.to_string();
    match err {
        DataSockError::UnsafeParent { .. } => RegisterError::WaitSocket(msg),
        DataSockError::Connect { ref source, .. }
            if matches!(
                source.kind(),
                ErrorKind::NotFound | ErrorKind::ConnectionRefused | ErrorKind::PermissionDenied
            ) =>
        {
            RegisterError::WaitSocket(msg)
        }
        DataSockError::Connect { .. }
        | DataSockError::PeerUid { .. }
        | DataSockError::Io(_)
        | DataSockError::Json(_)
        | DataSockError::Rejected { .. }
        | DataSockError::WrongFdCount { .. }
        | DataSockError::InvalidRequest(_) => RegisterError::RetryBackoff(msg),
    }
}

/// Resolve `<bus_dir>/data.sock` using an explicit path, `RMUXAI_DATA_SOCK`, `RMUXAI_BUS_DIR`,
/// or the standard `$HOME/.local/bin/.rmuxai/bus/data.sock` location.
///
/// # Errors
/// Returns an error if no data socket path can be determined.
pub fn resolve_data_socket(explicit: Option<&Path>) -> Result<PathBuf, String> {
    agent_dp_wire::resolve_data_socket(explicit, None)
        .ok_or_else(|| "HOME not set and --data-sock not provided".to_owned())
}

fn parse_mode(mode: &str) -> Result<DataChannelMode, String> {
    DataChannelMode::parse(mode.trim())
        .ok_or_else(|| format!("unsupported data.sock channel mode {mode:?}"))
}

/// One active ephemeral FD-bound listener on `<bus_dir>/data.sock`.
pub struct DataSockListener {
    inner: WireDataSockListener,
}

impl DataSockListener {
    /// Register a listener for `capability` on `data_sock_path`.
    ///
    /// # Errors
    /// Returns an error if `data.sock` fails verification, is unreachable, or refuses registration.
    #[cfg_attr(
        not(target_os = "linux"),
        expect(
            dead_code,
            reason = "used by Linux single-app Wayland worker (wayland_app.rs)"
        )
    )]
    pub fn register(
        data_sock_path: &Path,
        capability: &str,
        modes: &[&str],
        paired_control: bool,
        max_channels: usize,
    ) -> Result<Self, String> {
        Self::register_or_stop(
            data_sock_path,
            capability,
            modes,
            paired_control,
            max_channels,
            None,
        )
        .map_err(|e| e.to_string())?
        .ok_or_else(|| "listener registration interrupted".to_owned())
    }

    /// Register a listener for `capability` on `data_sock_path`, returning `Ok(None)` immediately
    /// if `stop_fd` becomes readable while waiting for `agent-busd`'s registration ack.
    ///
    /// # Errors
    /// Returns [`RegisterError::WaitSocket`] for missing/refused socket paths and
    /// [`RegisterError::RetryBackoff`] for rejections, timeouts, or mid-handshake I/O failures.
    pub fn register_or_stop(
        data_sock_path: &Path,
        capability: &str,
        modes: &[&str],
        paired_control: bool,
        max_channels: usize,
        stop_fd: Option<RawFd>,
    ) -> Result<Option<Self>, RegisterError> {
        let parsed_modes = modes
            .iter()
            .map(|m| parse_mode(m))
            .collect::<Result<Vec<_>, _>>()
            .map_err(RegisterError::RetryBackoff)?;
        let params = DataListenParams {
            capability: capability.to_owned(),
            modes: parsed_modes,
            paired_control: Some(paired_control),
            max_channels: Some(max_channels),
            allow_hosts: None,
            meta: None,
        };
        WireDataSockListener::register_or_stop(data_sock_path, params, HANDSHAKE_TIMEOUT, stop_fd)
            .map(|opt| opt.map(|inner| Self { inner }))
            .map_err(classify_register_error)
    }

    /// Wait up to `timeout` using `poll(2)` for one incoming peer channel on this listener,
    /// waking immediately and returning `Ok(None)` if `stop_fd` becomes readable.
    ///
    /// # Errors
    /// Returns an error on `poll(2)` failure, EOF, or malformed delivery.
    #[cfg_attr(
        all(not(target_os = "linux"), not(test)),
        expect(
            dead_code,
            reason = "used by platform-neutral multi-monitor worker (wired on Linux; macOS ScreenCaptureKit lands in Phase 3)"
        )
    )]
    pub fn accept_timeout_or_stop(
        &mut self,
        timeout: Duration,
        stop_fd: Option<RawFd>,
    ) -> Result<Option<(ListenerAcceptNotice, Vec<OwnedFd>)>, String> {
        let Some(sfd) = stop_fd else {
            return self
                .inner
                .accept_timeout(timeout)
                .map_err(|e| e.to_string());
        };
        let deadline = Instant::now() + timeout;
        loop {
            let Some(rem) = deadline.checked_duration_since(Instant::now()) else {
                return Ok(None);
            };
            let timeout_ms = rem.as_millis().min(libc::c_int::MAX as u128) as libc::c_int;
            let mut fds = [
                libc::pollfd {
                    fd: self.inner.as_raw_fd(),
                    events: libc::POLLIN,
                    revents: 0,
                },
                libc::pollfd {
                    fd: sfd,
                    events: libc::POLLIN,
                    revents: 0,
                },
            ];
            // SAFETY: `fds` references two live open descriptors (`self.inner`'s Unix socket and
            // caller-owned `stop_fd`).
            let rc = unsafe { libc::poll(fds.as_mut_ptr(), 2, timeout_ms.max(1)) };
            if rc == 0 {
                return Ok(None);
            }
            if rc < 0 {
                let err = std::io::Error::last_os_error();
                if err.kind() == ErrorKind::Interrupted {
                    continue;
                }
                return Err(format!("poll listener: {err}"));
            }
            if fds[1].revents != 0 {
                return Ok(None);
            }
            if (fds[0].revents & (libc::POLLIN | libc::POLLHUP | libc::POLLERR | libc::POLLNVAL))
                != 0
            {
                let rem = deadline
                    .saturating_duration_since(Instant::now())
                    .max(Duration::from_millis(1));
                return self.inner.accept_timeout(rem).map_err(|e| e.to_string());
            }
        }
    }

    /// Wait for either an incoming peer channel OR `stop_fd` becoming readable (zero timers).
    ///
    /// # Errors
    /// Returns [`AcceptError::BusClosed`] or [`AcceptError::BadDelivery`].
    pub fn accept_or_stop(
        &mut self,
        stop_fd: RawFd,
    ) -> Result<Option<(ListenerAcceptNotice, Vec<OwnedFd>)>, AcceptError> {
        self.inner.accept_or_stop(stop_fd)
    }
}

/// Dial a remote plain `reliable_stream` capability in-place over `<bus_dir>/data.sock`.
///
/// # Errors
/// Returns an error if `data.sock` is unreachable, fails verification, or refuses the capability.
pub fn open_reliable_stream(
    data_sock_path: &Path,
    host: &str,
    capability: &str,
) -> Result<UnixStream, String> {
    let mut params = DataOpenParams::reliable(host, capability);
    params.framing = DataChannelFraming::Raw;
    DataSockClient::open_reliable_with(data_sock_path, params, HANDSHAKE_TIMEOUT)
        .map(|(stream, _)| stream)
        .map_err(|e| format!("{e}"))
}

/// Dial a remote `paired_control = true` split capability (`datagram` or `latest_wins`) over
/// `<bus_dir>/data.sock`, returning `(ctrl_stream, data_stream)` received via `SCM_RIGHTS`.
///
/// # Errors
/// Returns an error if `data.sock` is unreachable, fails verification, or refuses the capability.
pub fn open_split_stream(
    data_sock_path: &Path,
    host: &str,
    capability: &str,
    mode: &str,
) -> Result<(UnixStream, UnixStream), String> {
    let mode = parse_mode(mode)?;
    DataSockClient::open_split(data_sock_path, host, capability, mode, HANDSHAKE_TIMEOUT)
        .map_err(|e| format!("{e}"))
}

#[cfg(test)]
mod tests {
    use std::io::{BufRead as _, BufReader, Write as _};
    use std::os::unix::fs::PermissionsExt as _;
    use std::os::unix::net::UnixListener;
    use std::sync::atomic::{AtomicU64, Ordering};
    use std::thread;

    use local_sock::SelfPipe;

    use super::*;

    static TEST_SEQ: AtomicU64 = AtomicU64::new(0);

    fn short_test_dir() -> PathBuf {
        let dir = PathBuf::from(format!(
            "/tmp/g3d-ds-{}-{}",
            std::process::id(),
            TEST_SEQ.fetch_add(1, Ordering::Relaxed)
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("mkdir");
        std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o700)).expect("chmod");
        dir
    }

    #[test]
    fn accept_classifies_bad_delivery_separately_from_bus_eof() {
        let dir = short_test_dir();
        let sock_path = dir.join("d.sock");
        let srv = UnixListener::bind(&sock_path).expect("bind fake data.sock");

        let server = thread::spawn(move || {
            let (mut peer_w, _) = srv.accept().expect("accept");
            let mut req = String::new();
            BufReader::new(peer_w.try_clone().expect("clone"))
                .read_line(&mut req)
                .expect("read listen");
            peer_w
                .write_all(b"{\"ok\":true,\"channel_id\":1}\n")
                .expect("ack");

            // 1. Malformed JSON without FDs -> BadDelivery (listener stays alive, D7).
            peer_w.write_all(b"{not-json\n").expect("write bad json");
            // 2. Complete valid ListenerAcceptNotice JSON with 0 FDs instead of paired_control=2 FDs -> BadDelivery.
            let valid_notice = serde_json::to_string(&ListenerAcceptNotice {
                caller: "peer".to_owned(),
                capability: "stage.desk.test/v1".to_owned(),
                channel_id: 1,
                mode: DataChannelMode::LatestWins,
                paired_control: true,
                framing: DataChannelFraming::Raw,
                max_datagram_payload: 1200,
                meta: None,
            })
            .expect("serialize notice");
            peer_w
                .write_all(format!("{valid_notice}\n").as_bytes())
                .expect("write missing fds");
            // 3. Peer drops socket -> BusClosed so supervisor knows to reconnect.
            drop(peer_w);
        });

        let stop = SelfPipe::new().expect("stop pipe");
        let mut listener = DataSockListener::register_or_stop(
            &sock_path,
            "stage.desk.test/v1",
            &["latest_wins"],
            true,
            1,
            Some(stop.read_fd()),
        )
        .expect("register")
        .expect("listener");

        let err1 = listener
            .accept_or_stop(stop.read_fd())
            .expect_err("bad json");
        assert!(
            matches!(err1, AcceptError::BadDelivery(_)),
            "expected BadDelivery for malformed JSON, got {err1:?}"
        );

        let err2 = listener
            .accept_or_stop(stop.read_fd())
            .expect_err("wrong fd count");
        assert!(
            matches!(err2, AcceptError::BadDelivery(ref msg) if msg.contains("FD") || msg.contains("fd")),
            "expected BadDelivery citing wrong FD count, got {err2:?}"
        );

        let err3 = listener.accept_or_stop(stop.read_fd()).expect_err("eof");
        assert!(
            matches!(err3, AcceptError::BusClosed(_)),
            "expected BusClosed on peer EOF, got {err3:?}"
        );

        server.join().expect("server thread");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn accept_timeout_or_stop_wakes_immediately_on_stop_signal() {
        struct ScratchDir(PathBuf);
        impl Drop for ScratchDir {
            fn drop(&mut self) {
                let _ = std::fs::remove_dir_all(&self.0);
            }
        }

        let dir = ScratchDir(short_test_dir());
        let sock_path = dir.0.join("d.sock");
        let srv = UnixListener::bind(&sock_path).expect("bind fake data.sock");

        let (ack_tx, ack_rx) = std::sync::mpsc::channel::<()>();
        let server = thread::spawn(move || {
            let (mut peer_w, _) = srv.accept().expect("accept");
            let mut req = String::new();
            BufReader::new(peer_w.try_clone().expect("clone"))
                .read_line(&mut req)
                .expect("read listen");
            peer_w
                .write_all(b"{\"ok\":true,\"channel_id\":1}\n")
                .expect("ack");
            let _ = ack_tx.send(());
            // Keep socket open until test drops listener; never send a delivery.
            let mut sink = String::new();
            let _ = BufReader::new(peer_w).read_line(&mut sink);
        });

        let stop = SelfPipe::new().expect("stop pipe");
        let mut listener = DataSockListener::register_or_stop(
            &sock_path,
            "stage.desk.test/v1",
            &["latest_wins"],
            true,
            1,
            Some(stop.read_fd()),
        )
        .expect("register")
        .expect("listener");
        ack_rx
            .recv_timeout(Duration::from_secs(2))
            .expect("server acked");

        let stop_fd = stop.read_fd();
        let (entered_tx, entered_rx) = std::sync::mpsc::channel::<()>();
        let waiter = thread::spawn(move || {
            let _ = entered_tx.send(());
            let res = listener.accept_timeout_or_stop(Duration::from_secs(15), Some(stop_fd));
            drop(listener);
            res
        });

        entered_rx
            .recv_timeout(Duration::from_secs(2))
            .expect("waiter started");
        let t0 = Instant::now();
        stop.signal();
        let accepted = waiter
            .join()
            .expect("waiter joined")
            .expect("accept_timeout_or_stop ok");
        assert!(
            accepted.is_none(),
            "stop_fd must interrupt accept_timeout_or_stop with Ok(None)"
        );
        assert!(
            t0.elapsed() < Duration::from_secs(1),
            "accept_timeout_or_stop must wake immediately on stop_fd (elapsed={:?})",
            t0.elapsed()
        );

        server.join().expect("server joined");
        drop(dir);
    }
}
