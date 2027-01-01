//! The pure-Rust Wayland server (Linux only): wire codec, fd passing, object map, registry, epoll
//! loop, `wl_shm` pools and the compositor state machine, adapted from Makepad's
//! `libs/wayland_server` (MIT, see the crate's `NOTICE`). [`host`] runs it on a thread behind the
//! public [`crate::WaylandHost`].
pub(crate) mod compositor;
pub(crate) mod core;
pub(crate) mod damage;
pub(crate) mod host;
pub(crate) mod proto;
pub(crate) mod schema;
pub(crate) mod server;
pub(crate) mod shm;
pub(crate) mod sys;
#[cfg(any(test, feature = "test-client"))]
pub(crate) mod test_client;
pub(crate) mod transport;
pub(crate) mod wire;

#[cfg(test)]
mod tests;
