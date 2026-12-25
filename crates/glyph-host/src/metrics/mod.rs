//! Live runtime metrics & introspection snapshots (7-phase frame timings, percentiles, jank/wake
//! telemetry, RSS/CPU/VRAM memory, provider and GPU surface telemetry) exposed over
//! `ControlCommand::Inspect`, `ControlCommand::SampleFrames`, and the native `PerfHud` overlay.

mod diagnostics;
mod hud;
mod process;
mod rings;
mod tracker;
mod types;

#[cfg(test)]
mod test_helpers;
#[cfg(test)]
mod tests;

pub use self::diagnostics::*;
pub use self::process::*;
pub use self::tracker::*;
pub use self::types::*;
