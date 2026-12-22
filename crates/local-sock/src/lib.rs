//! Hardened local Unix-domain socket, `SCM_RIGHTS` FD passing, 5-op binary `data_fd` framing,
//! and private-directory primitives shared across `glyph3d-rs`.
//!
//! Zero serialization crates, zero async runtime: `libc` only on Unix.
//! [`sync`] is the one rule these crates share for a lock another thread panicked under.
//! Event loops in [`server::run_accept_loop`] block in `poll(2)` with zero timers; the only
//! bounded wait in this crate is the stale-socket probe ceiling (1 s).

#[cfg(unix)]
pub mod creds;
pub mod data_frame;
pub mod dir;
#[cfg(unix)]
pub mod fd_pass;
pub mod fs_watch;
#[cfg(unix)]
pub mod pipe;
#[cfg(unix)]
pub mod ready;
#[cfg(unix)]
pub mod server;
pub mod sync;

#[cfg(unix)]
pub use creds::{current_euid, current_uid, peer_uid, verify_peer_uid};
pub use data_frame::{
    read_data_frame, write_data_frame, DataFrame, DataFrameError, DataFrameOp, PathTelemetry,
    DATA_FRAME_HEADER_LEN, MAX_DATA_FRAME_PAYLOAD, OP_DATAGRAM, OP_PATH_TELEMETRY,
    OP_STREAM_APPEND, OP_STREAM_NEW, OP_STREAM_RESET, PATH_TELEMETRY_WIRE_LEN, RESET_BOTH,
    RESET_INBOUND, RESET_OUTBOUND, STREAM_RESET_WIRE_LEN, TELEMETRY_FLAG_CONGESTED,
    TELEMETRY_FLAG_MTU_CHANGED, TELEMETRY_FLAG_STALLED_50MS,
};
pub use dir::{
    check_replaceable, ensure_private_dir, ensure_trusted_output_parent, read_bounded,
    sweep_stale_tmp_files, verify_existing_private_dir, write_atomic,
};
#[cfg(unix)]
pub use dir::{check_socket_dir, check_socket_parent, ensure_socket_dir, ensure_socket_parent};
#[cfg(unix)]
pub use fd_pass::{recv_split_pair, recv_with_fds, send_split_pair, send_with_fds, MAX_PASS_FDS};
pub use fs_watch::PathWatcher;
#[cfg(unix)]
pub use fs_watch::{SocketWatcher, WatchEvent, WatchWake};
#[cfg(unix)]
pub use pipe::{drain_fd, signal_fd, SelfPipe};
#[cfg(unix)]
pub use ready::{accepts_before_exit, ProcessExit};
#[cfg(unix)]
pub use server::{
    is_fatal_listener_error, is_transient_peer_accept_error, lock_file_path, run_accept_loop,
    AcceptConfig, AcceptHandler, AcceptLoopHandle, AcceptLoopState, BindError, BindOptions,
    BoundSocket, ClientSlotGuard, SocketLock,
};

/// Cached hostname of the local machine (`gethostname(2)` on Unix, falling back to `HOSTNAME`).
#[must_use]
pub fn local_machine_hostname() -> Option<&'static str> {
    static HOST: std::sync::OnceLock<Option<String>> = std::sync::OnceLock::new();
    HOST.get_or_init(detect_local_hostname).as_deref()
}

fn detect_local_hostname() -> Option<String> {
    #[cfg(unix)]
    {
        let mut buf = [0u8; 256];
        // SAFETY: `buf` is valid writable storage of length `buf.len()`; `gethostname` writes at
        // most `buf.len()` bytes and we search for NUL within `buf.len()`.
        let rc = unsafe { libc::gethostname(buf.as_mut_ptr().cast(), buf.len()) };
        if rc == 0 {
            let end = buf.iter().position(|&b| b == 0).unwrap_or(buf.len());
            if let Ok(s) = std::str::from_utf8(&buf[..end]) {
                let trimmed = s.trim();
                if !trimmed.is_empty() {
                    return Some(trimmed.to_owned());
                }
            }
        }
    }
    std::env::var("HOSTNAME")
        .ok()
        .map(|s| s.trim().to_owned())
        .filter(|s| !s.is_empty())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn local_machine_hostname_returns_non_empty_consistent_value() {
        let first = local_machine_hostname();
        let second = local_machine_hostname();
        assert_eq!(first, second);
        if let Some(h) = first {
            assert!(!h.is_empty());
            assert!(!h.contains('\0'));
        }
    }
}
