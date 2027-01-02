//! `glyph-appboxd`: library backing the single zero-idle `glyph-appbox` binary (macOS `Virtualization.framework` supervisor, CLI,
//! Stage `remote` v2 `vsock` relay, disk-welded checkpoint lifecycle, and M0 empirical spike
//! harness.

pub mod cli;
pub mod config;
pub mod daemon;
pub mod doctor;
pub mod image;
pub mod lifecycle;
pub mod remote_relay;
pub mod spikes;
