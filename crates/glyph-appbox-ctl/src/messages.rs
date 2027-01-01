//! Control sideband message schema exchanged over `AF_VSOCK :5000`.

use std::fmt;

use serde::{Deserialize, Serialize};

/// Control sideband message exchanged between `glyph-appboxd` (host) and a guest daemon.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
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

impl fmt::Debug for CtlMessage {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::EpochHello {
                unix_ns,
                entropy: _,
                host_caps,
            } => f
                .debug_struct("EpochHello")
                .field("unix_ns", unix_ns)
                .field("entropy", &"<redacted 32B>")
                .field("host_caps", host_caps)
                .finish(),
            Self::GuestReady {
                guest_os,
                arch,
                live_surfaces,
            } => f
                .debug_struct("GuestReady")
                .field("guest_os", guest_os)
                .field("arch", arch)
                .field("live_surfaces", live_surfaces)
                .finish(),
            Self::MountOverlay { device, mountpoint } => f
                .debug_struct("MountOverlay")
                .field("device", device)
                .field("mountpoint", mountpoint)
                .finish(),
            Self::Exec { argv, cwd, env } => f
                .debug_struct("Exec")
                .field("argv", argv)
                .field("cwd", cwd)
                .field("env_count", &env.len())
                .finish(),
            Self::ExecReply { pid } => f.debug_struct("ExecReply").field("pid", pid).finish(),
            Self::Kill { pid, signal } => f
                .debug_struct("Kill")
                .field("pid", pid)
                .field("signal", signal)
                .finish(),
            Self::ProcExit { pid, code } => f
                .debug_struct("ProcExit")
                .field("pid", pid)
                .field("code", code)
                .finish(),
            Self::OpenUri { uri } => f.debug_struct("OpenUri").field("uri", uri).finish(),
            Self::Shutdown => f.write_str("Shutdown"),
            Self::Ping { nonce } => f.debug_struct("Ping").field("nonce", nonce).finish(),
            Self::Pong { nonce } => f.debug_struct("Pong").field("nonce", nonce).finish(),
            Self::RequestFull { surface_id } => f
                .debug_struct("RequestFull")
                .field("surface_id", surface_id)
                .finish(),
            Self::Error { message } => f.debug_struct("Error").field("message", message).finish(),
        }
    }
}
