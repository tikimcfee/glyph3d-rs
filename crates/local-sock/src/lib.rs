//! Hardened local Unix-domain socket and private-directory primitives shared across `glyph3d-rs`.
//!
//! Zero domain types, zero serialization crates, zero async runtime: `libc` only on Unix.
//! Event loops in [`server::run_accept_loop`] block in `poll(2)` with zero timers; the only
//! bounded waits in this crate are the inherited startup-only `wall_compat` lock retry (100 ms
//! for fork-before-exec) and stale-socket probe ceiling (1 s).

#[cfg(unix)]
pub mod creds;
pub mod dir;
pub mod fs_watch;
#[cfg(unix)]
pub mod pipe;
#[cfg(unix)]
pub mod server;

#[cfg(unix)]
pub use creds::{current_euid, current_uid, peer_uid, verify_peer_uid};
#[cfg(unix)]
pub use dir::{check_socket_dir, check_socket_parent, ensure_socket_dir, ensure_socket_parent};
pub use dir::{
    ensure_private_dir, ensure_trusted_output_parent, sweep_stale_tmp_files,
    verify_existing_private_dir,
};
pub use fs_watch::PathWatcher;
#[cfg(unix)]
pub use fs_watch::{SocketWatcher, WatchEvent, WatchWake};
#[cfg(unix)]
pub use pipe::{drain_fd, signal_fd, SelfPipe};
#[cfg(unix)]
pub use server::{
    is_fatal_listener_error, is_transient_peer_accept_error, lock_file_path, run_accept_loop,
    AcceptConfig, AcceptHandler, AcceptLoopHandle, AcceptLoopState, BindError, BindOptions,
    BoundSocket, ClientSlotGuard, LockOptions, SocketLock,
};
