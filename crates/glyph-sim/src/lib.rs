//! Zero-dependency deterministic fault-injection simulation harness for `glyph3d-rs`,
//! `g3d-termd`, and `rmuxai` verification suites.
//!
//! Adapted from the MIT-licensed `anomalyco/blood` simulation standard library
//! (`std/sim/{env,fs,net}.blood`; see `NOTICE`).
//!
//! ## Architecture
//! - [`env`]: [`ChoiceSource`] trait (choice `0` = healthy, for automatic ShortLex shrinking with
//!   `glyph-verify::Tape`), built-in [`SimTape`], monotonic virtual [`SimClock`], and [`SimEnv`].
//! - [`fs`]: two-tier crash-consistent virtual filesystem (`SimFs`) with `fsync`/dir-fsync
//!   durability barriers, volatile ordered write barriers, file/byte-range locks, deterministic
//!   mutating-edge cuts, and **intra-512 B subsector write tears**.
//! - [`net`]: deterministic virtual IPv4/IPv6/local stream & datagram network (`SimNet`) plus
//!   virtual-clock level/edge-triggered [`SimPoll`] with directional/symmetric partitions and
//!   tape-driven short-I/O (`I10`), `EAGAIN`, drop, delay/jitter, and reset faults.
//! - [`error`]: host-independent [`SimIoError`] / [`SimIoKind`] taxonomy convertible to
//!   [`std::io::Error`].

#![forbid(unsafe_code)]

pub mod env;
pub mod error;
pub mod fs;
pub mod net;

pub use env::{mix64, ChoiceSource, SimClock, SimEnv, SimTape, TapeMode, SPLITMIX_GAMMA};
pub use error::{SimIoError, SimIoKind, SimResult};
