//! Control sideband message schema exchanged over `AF_VSOCK :5000`.

use serde::{Deserialize, Serialize};

/// Control sideband message exchanged between `glyph-appboxd` (host) and a guest daemon.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum CtlMessage {
    /// Host -> Guest: opens a new control epoch after boot, snapshot restore, or reconnect.
    ///
    /// Guest sets its wall clock to `unix_ns`, credits `entropy` to the kernel RNG, and replies
    /// with [`CtlMessage::GuestReady`].
    EpochHello {
        unix_ns: u64,
        entropy: [u8; 32],
        #[serde(default)]
        host_caps: Vec<String>,
    },
    /// Guest -> Host: acknowledges [`CtlMessage::EpochHello`] and reports active surface IDs.
    GuestReady {
        guest_os: String,
        arch: String,
        #[serde(default)]
        live_surfaces: Vec<u64>,
    },
    /// Host -> Guest (Linux): mounts the read-write user overlay block device after golden restore.
    MountOverlay { device: String, mountpoint: String },
    /// Host -> Guest: launch an application process inside the guest.
    Exec {
        argv: Vec<String>,
        #[serde(default)]
        cwd: Option<String>,
        #[serde(default)]
        env: Vec<(String, String)>,
    },
    /// Guest -> Host: reply to [`CtlMessage::Exec`] with the spawned guest PID.
    ExecReply { pid: u32 },
    /// Host -> Guest: deliver a POSIX signal to a running guest PID.
    Kill { pid: u32, signal: i32 },
    /// Guest -> Host: notification that a tracked guest process exited.
    ProcExit { pid: u32, code: i32 },
    /// Guest -> Host: request opening an external URI via the host desktop handler.
    OpenUri { uri: String },
    /// Host -> Guest: request clean guest shutdown (flush/unmount overlay before poweroff).
    Shutdown,
    /// Bidirectional liveness probe (used by explicit CLI `doctor`/spike probes, never timers).
    Ping { nonce: u64 },
    /// Reply to [`CtlMessage::Ping`].
    Pong { nonce: u64 },
    /// Host -> Guest: ask guest to emit a fresh full frame for `surface_id`.
    RequestFull { surface_id: u64 },
    /// Structured non-fatal error reply for the most recent request.
    Error { message: String },
}
