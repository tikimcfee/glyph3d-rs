//! Non-blocking event-stream + per-caller blocking RPC client for `g3d-termd` (protocol 1.10).
//!
//! Architecture:
//! - One Unix stream socket (either a local `termd-<ns>.sock` or a `rmuxai` `stream.sock` dialed
//!   with 1-line JSON `{"op":"dial","host":H,"service":"termd/<ns>"}\n`), split into a
//!   `Mutex<Option<UnixStream>>` write handle and a dedicated background reader thread.
//! - Callers from any thread allocate a `req` id, register a one-shot reply channel in a
//!   lock-only map (never held across socket I/O), write the request frame, and block only
//!   themselves on `recv_timeout`.
//! - All wire types and framing come directly from `g3d-wire`; this crate holds zero synthetic
//!   `wire_seq`, zero `PendingEffect` role/lease guessing, and zero client-side recall.
//! - On `ERROR restart` or unexpected socket drop:
//!   - Local sockets dial the holder directly, verify `WELCOME.instance`, and pipeline all `N`
//!     active `subscribe` requests in ONE write burst (`1 RTT`).
//!   - `Target::BusStream` connections try ONE redial of `stream.sock` (seamlessly riding a remote
//!     `g3d-termd` upgrade while host & bus stay up), and immediately surface any `BusDialError`
//!     (`host_offline`, `not_ready`, `bus_down`, `timeout`, `refused`, etc.) or `ENOENT`/`ECONNREFUSED`
//!     as `Event::Disconnected` with zero retry loop so `BusLinkWatcher` drives recovery.

mod connect;
mod control;
mod handle;
mod reader;
mod reconnect;
mod route;
mod state;
mod types;

#[cfg(test)]
mod tests;

pub use connect::Termd;
pub use handle::TermdHandle;
pub use types::{
    namespace_left, subscribe_cells, subscribe_raw, BusDialError, ConnectOptions, Error, Event,
    SubscribeExt, TakeOptions, TerminalsFollow, TerminalsFollowEvent, View, WelcomeExt,
    DEFAULT_REQUEST_TIMEOUT, NAMESPACE_LEFT,
};
