//! Direct Unix-socket client & discovery for `agent bus run`'s mux socket
//! (`<rmuxai data dir>/bus/mux.sock`).
//!
//! The wall is a GUI, never a bridge supervisor: `agent bus run` serves `mux.sock` (`0600`,
//! user-only directory, peer UID checked), and the wall simply dials it like a local `g3d-termd`
//! socket. Absence or EOF is a link state (`Reconnecting(BusDropped)`), watched passively via
//! `SocketWatcher` and retried on OS wake, network, `Alive`, or user retry.

use std::fmt;
use std::io;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::Arc;
use std::thread;
use std::time::Duration;

use termd_client::{code, Error, Target};

use crate::hub::{HubOptions, SessionHub};

/// Upper bound on mux RPCs (`list_remote`, off-thread `subscribe`) so a stalled remote bus hop
/// never waits for `termd-client`'s 30 s default request timeout.
pub(crate) const MUX_REQUEST_TIMEOUT: Duration = Duration::from_secs(5);

/// Structured failure returned when attaching or listing a remote `<host>/<ns>/<terminal>`
/// through `agent bus run`'s mux socket.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum RemoteAttachError {
    /// Target host is not linked on the bus (`no_host`): an unlinked SSH fallback is allowed.
    NoHost(String),
    /// Remote host refused to serve the requested namespace (`refused`).
    Refused(String),
    /// Target host is up, and the named terminal does not exist (`no_terminal`).
    NoTerminal(String),
    /// Target host hit its input-session cap (`too_many`).
    TooMany(String),
    /// Malformed remote terminal id or unsupported request (`bad_request` / `unsupported`).
    BadRequest(String),
    /// Local `agent bus run` mux socket is absent, stopped, or does not advertise `mux` +
    /// `link_state`: an unlinked SSH fallback (when supplied) is allowed; restored/direct
    /// panels treat this as `Reconnecting(BusDropped)`.
    BridgeUnavailable(String),
    /// Other transport or protocol failure.
    Other(String),
}

impl RemoteAttachError {
    /// Whether this failure means the host is unlinked or the local bus mux socket is unavailable,
    /// so an explicit unlinked-host SSH fallback (when provided) may be used.
    ///
    /// Linked-host refusals (`NoTerminal`, `Refused`, `TooMany`, `BadRequest`) must NEVER fall
    /// back to SSH.
    pub const fn allows_unlinked_fallback(&self) -> bool {
        matches!(self, Self::NoHost(_) | Self::BridgeUnavailable(_))
    }

    pub(crate) fn from_termd_error(err: Error) -> Self {
        match err.code() {
            Some(code::NO_HOST) => Self::NoHost(err.to_string()),
            Some(code::REFUSED) => Self::Refused(err.to_string()),
            Some(code::NO_TERMINAL) => Self::NoTerminal(err.to_string()),
            Some(code::TOO_MANY) => Self::TooMany(err.to_string()),
            Some(code::BAD_REQUEST | code::UNSUPPORTED) => Self::BadRequest(err.to_string()),
            _ => Self::Other(err.to_string()),
        }
    }
}

impl fmt::Display for RemoteAttachError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::NoHost(m)
            | Self::Refused(m)
            | Self::NoTerminal(m)
            | Self::TooMany(m)
            | Self::BadRequest(m)
            | Self::BridgeUnavailable(m)
            | Self::Other(m) => f.write_str(m),
        }
    }
}

impl std::error::Error for RemoteAttachError {}

/// Extracts the mux Unix socket path from `agent bus status --json` output: prefers the explicit
/// `"mux_socket"` field, falling back to sibling `mux.sock` beside `"client_url"`'s `bus.sock`.
pub fn parse_mux_socket_from_bus_status(doc: &serde_json::Value) -> Option<PathBuf> {
    if let Some(path) = doc
        .get("mux_socket")
        .and_then(serde_json::Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        return Some(PathBuf::from(path));
    }
    if let Some(url) = doc
        .get("client_url")
        .and_then(serde_json::Value::as_str)
        .map(str::trim)
    {
        if let Some(rest) = url.strip_prefix("unixsock-stream/") {
            if !rest.is_empty() {
                let bus_sock = Path::new(rest);
                if let Some(dir) = bus_sock.parent() {
                    return Some(dir.join("mux.sock"));
                }
            }
        }
    }
    None
}

/// Computes the conventional `<rmuxai data dir>/bus/mux.sock` path without spawning any process:
/// `<agent_program.parent()>/.rmuxai/bus/mux.sock` when `agent_program` has an explicit directory,
/// else `$HOME/.local/bin/.rmuxai/bus/mux.sock`.
pub fn default_mux_socket_path(agent_program: Option<&Path>) -> Option<PathBuf> {
    if let Some(dir) = agent_program
        .and_then(Path::parent)
        .filter(|p| !p.as_os_str().is_empty())
    {
        return Some(dir.join(".rmuxai").join("bus").join("mux.sock"));
    }
    let home = std::env::var_os("HOME").filter(|h| !h.is_empty())?;
    Some(
        PathBuf::from(home)
            .join(".local")
            .join("bin")
            .join(".rmuxai")
            .join("bus")
            .join("mux.sock"),
    )
}

/// Discovers `agent bus run`'s mux socket path by querying `<agent> bus status --json` once (when
/// `agent_program` is given) and falling back to [`default_mux_socket_path`]. Call on a background
/// thread (such as startup connect), never on Frame 1 of the window thread.
pub fn discover_mux_socket(agent_program: Option<&Path>) -> Option<PathBuf> {
    if let Some(prog) = agent_program {
        let mut cmd = Command::new(prog);
        cmd.args(["bus", "status", "--json"])
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::null());
        if let Ok(output) = output_with_etxtbsy_retry(&mut cmd) {
            if output.status.success() {
                if let Ok(doc) = serde_json::from_slice::<serde_json::Value>(&output.stdout) {
                    if let Some(path) = parse_mux_socket_from_bus_status(&doc) {
                        return Some(path);
                    }
                }
            }
        }
    }
    default_mux_socket_path(agent_program)
}

/// Connects a [`SessionHub`] to an existing mux Unix socket (`<rmuxai data dir>/bus/mux.sock`)
/// and verifies that its `WELCOME` advertises both `mux` and `link_state` features.
pub(crate) fn connect_mux_socket(
    target: &Target,
    mut options: HubOptions,
    wake: Arc<dyn Fn() + Send + Sync>,
) -> Result<SessionHub, RemoteAttachError> {
    options.connect.request_timeout = options.connect.request_timeout.min(MUX_REQUEST_TIMEOUT);
    let sock_path = target
        .resolve_socket()
        .map_err(RemoteAttachError::BridgeUnavailable)?;
    let mut attempt = 0u8;
    let hub = loop {
        match SessionHub::connect_with(target, options.clone(), Arc::clone(&wake)) {
            Ok(hub) => break hub,
            Err(Error::Io(ref io_err))
                if io_err.kind() == io::ErrorKind::ConnectionRefused
                    && sock_path.exists()
                    && attempt < 16 =>
            {
                // Bridge the microsecond `bind()` -> `listen()` window on a freshly bound socket.
                attempt += 1;
                thread::yield_now();
            }
            Err(err) => {
                return Err(RemoteAttachError::BridgeUnavailable(format!(
                    "mux connect {}: {err}",
                    sock_path.display()
                )));
            }
        }
    };

    let welcome = hub.welcome();
    if !welcome.has_feature("mux") || !welcome.has_feature("link_state") {
        return Err(RemoteAttachError::BridgeUnavailable(format!(
            "mux socket {} does not advertise required mux + link_state features (got {:?})",
            sock_path.display(),
            welcome.features
        )));
    }
    Ok(hub)
}

fn output_with_etxtbsy_retry(cmd: &mut Command) -> io::Result<std::process::Output> {
    const ETXTBSY: i32 = 26;
    for attempt in 0..8 {
        match cmd.output() {
            Ok(out) => return Ok(out),
            Err(err) if err.raw_os_error() == Some(ETXTBSY) && attempt + 1 < 8 => {
                thread::yield_now();
            }
            Err(err) => return Err(err),
        }
    }
    unreachable!("loop always returns on the final attempt")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_mux_socket_prefers_explicit_field_and_falls_back_to_client_url() {
        let explicit = serde_json::json!({
            "mux_socket": "/var/lib/rmuxai/bus/mux.sock",
            "mux": "serving",
            "client_url": "unixsock-stream//home/user/.local/bin/.rmuxai/bus/bus.sock"
        });
        assert_eq!(
            parse_mux_socket_from_bus_status(&explicit),
            Some(PathBuf::from("/var/lib/rmuxai/bus/mux.sock"))
        );

        let fallback = serde_json::json!({
            "client_url": "unixsock-stream//home/user/.local/bin/.rmuxai/bus/bus.sock"
        });
        assert_eq!(
            parse_mux_socket_from_bus_status(&fallback),
            Some(PathBuf::from("/home/user/.local/bin/.rmuxai/bus/mux.sock"))
        );
    }

    #[test]
    fn default_mux_socket_derives_sibling_rmuxai_dir_from_agent_binary() {
        assert_eq!(
            default_mux_socket_path(Some(Path::new("/opt/bin/agent"))),
            Some(PathBuf::from("/opt/bin/.rmuxai/bus/mux.sock"))
        );
    }
}
