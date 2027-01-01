//! `glyph-guest-linuxd`: runs the `glyph-wayland` compositor and streams every toplevel to
//! Stage as its own `glyph-port::remote` v2 pane.
//!
//! Two modes, one binary:
//! - **Standalone** (any Linux host): a Wayland socket for local apps, and per-toplevel streams
//!   that Stage dials on a listening Unix socket (optionally announced to Stage's ControlPort)
//!   or that the daemon dials out to a relay socket.
//! - **VM / PID 1** ([`vm`]): mounts the guest's filesystems, reaps orphans, and dials the VM
//!   host over `AF_VSOCK` for each toplevel.
//!
//! The pixel, input and configure codecs are `glyph-port`'s; key codes come from
//! `glyph_media::keymap`. This crate owns only the guest side's state: [`pane::Pane`] (one
//! toplevel's stream), [`input::Seat`] (focus sequencing and input mapping) and the loop in
//! `daemon`.
pub mod cli;
pub mod ctl;
#[cfg(target_os = "linux")]
pub mod daemon;
pub mod input;
pub mod pane;
pub mod transport;
#[cfg(target_os = "linux")]
pub mod vm;
