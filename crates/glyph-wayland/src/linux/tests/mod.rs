//! Tests of the Linux server: the wire core, shm pools, the compositor driven directly, and the
//! public `WaylandHost` end to end over its Unix socket.
mod client;
mod compositor;
mod e2e;
mod host;
mod m3;
mod m4;
mod shm;
mod wire_core;
