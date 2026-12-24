//! Hardened local Unix-domain socket, `SCM_RIGHTS` FD passing, and private-directory primitives
//! shared across `glyph3d-rs`.
//!
//! Delegates core IPC primitives (`creds`, `dir`, `fd_pass`, `fs_watch`, `pipe`, `server`, `sock`)
//! to `rmux-ipc` (`libc`-only on Unix, zero serialization crates, zero async runtime).
//! [`sync`] is the one rule these crates share for a lock another thread panicked under; [`ready`]
//! adds `ProcessExit` and `accepts_before_exit`.

#[cfg(unix)]
pub mod ready;
pub mod sync;

#[cfg(unix)]
pub use rmux_ipc::{creds, fd_pass, pipe, server, sock};
pub use rmux_ipc::{dir, fs_watch};

#[cfg(unix)]
pub use ready::{accepts_before_exit, ProcessExit};
#[cfg(unix)]
pub use rmux_ipc::creds::{
    current_euid, current_uid, peer_pid, peer_pid_fd, peer_uid, peer_uid_fd, verify_peer_euid,
    verify_peer_euid_fd, verify_peer_uid, verify_peer_uid_fd,
};
pub use rmux_ipc::dir::{
    check_replaceable, ensure_private_dir, ensure_trusted_output_parent, read_bounded,
    sweep_stale_tmp_files, verify_existing_private_dir, write_atomic, write_atomic_with, AtomicFs,
    StdAtomicFs,
};
#[cfg(unix)]
pub use rmux_ipc::dir::{
    check_socket_dir, check_socket_parent, check_socket_path_len, ensure_socket_dir,
    ensure_socket_parent, max_socket_path_len, sun_path_size,
};
#[cfg(unix)]
pub use rmux_ipc::fd_pass::{
    recv_one_fd, recv_split_pair, recv_with_fds, recv_with_fds_fd, send_all_with_fds,
    send_split_pair, send_with_fds, send_with_fds_fd, MAX_PASS_FDS,
};
pub use rmux_ipc::fs_watch::PathWatcher;
#[cfg(unix)]
pub use rmux_ipc::fs_watch::{BusDirWatcher, EntryFilter, SocketWatcher, WatchEvent, WatchWake};
#[cfg(unix)]
pub use rmux_ipc::pipe::{drain_fd, drain_fd_eof, signal_fd, SelfPipe};
#[cfg(unix)]
pub use rmux_ipc::server::{
    bind_atomic_unix_socket, is_fatal_listener_error, is_transient_peer_accept_error,
    lock_file_path, run_accept_loop, AcceptConfig, AcceptHandler, AcceptLoopHandle,
    AcceptLoopState, BindError, BindOptions, BoundSocket, ClientSlotGuard, SocketFile, SocketLock,
};
#[cfg(unix)]
pub use rmux_ipc::sock::{
    configure_nosigpipe_fd, configure_nosigpipe_if_connected_fd, is_peer_write_closed_fd,
    read_exact_eintr, read_line_exact_deadline, read_line_exact_deadline_or_stop,
    read_line_with_fds_deadline, send_nosigpipe_fd, write_all_deadline,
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
