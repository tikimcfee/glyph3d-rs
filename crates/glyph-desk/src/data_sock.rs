//! `<bus_dir>/data.sock` client for `g3d-desk` (listener registration + snapshot/RT dial).
//!
//! Thin facade over [`agent_dp_wire`]'s hardened `DataSockClient` and `DataSockListener`,
//! inheriting `O_NOFOLLOW` `0700` parent checks, kernel peer-UID verification, single total
//! handshake deadlines, and chunk-safe `SCM_RIGHTS` line reassembly (`A-B2`, `A-B3`, `A-B4`).

use std::os::fd::{OwnedFd, RawFd};
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::time::Duration;

pub use agent_dp_wire::{AcceptError, ListenerAcceptNotice};
use agent_dp_wire::{
    DataChannelFraming, DataChannelMode, DataListenParams, DataOpenParams, DataSockClient,
    DataSockListener as WireDataSockListener,
};

/// Default wall-clock deadline for `data.sock` register/open handshakes.
const HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(5);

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
    match mode.trim() {
        "reliable_stream" => Ok(DataChannelMode::ReliableStream),
        "datagram" => Ok(DataChannelMode::Datagram),
        "latest_wins" => Ok(DataChannelMode::LatestWins),
        other => Err(format!("unsupported data.sock channel mode {other:?}")),
    }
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
            reason = "used by platform-neutral multi-monitor worker (wired on Linux; macOS ScreenCaptureKit lands in Phase 3)"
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
        )?
        .ok_or_else(|| "listener registration interrupted".to_owned())
    }

    /// Like [`Self::register`], returning `Ok(None)` immediately if `stop_fd` becomes readable
    /// while waiting for `agent-busd`'s registration ack.
    ///
    /// # Errors
    /// Returns an error if `data.sock` fails verification, is unreachable, or refuses registration.
    pub fn register_or_stop(
        data_sock_path: &Path,
        capability: &str,
        modes: &[&str],
        paired_control: bool,
        max_channels: usize,
        stop_fd: Option<RawFd>,
    ) -> Result<Option<Self>, String> {
        let parsed_modes = modes
            .iter()
            .map(|m| parse_mode(m))
            .collect::<Result<Vec<_>, _>>()?;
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
            .map_err(|e| format!("{e}"))
    }

    /// Wait up to `timeout` using `poll(2)` for one incoming peer channel on this listener.
    ///
    /// # Errors
    /// Returns an error on `poll(2)` failure, EOF, or malformed delivery.
    #[cfg_attr(
        not(target_os = "linux"),
        expect(
            dead_code,
            reason = "used by platform-neutral multi-monitor worker (wired on Linux; macOS ScreenCaptureKit lands in Phase 3)"
        )
    )]
    pub fn accept_timeout(
        &mut self,
        timeout: Duration,
    ) -> Result<Option<(ListenerAcceptNotice, Vec<OwnedFd>)>, String> {
        self.inner
            .accept_timeout(timeout)
            .map_err(|e| e.to_string())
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
