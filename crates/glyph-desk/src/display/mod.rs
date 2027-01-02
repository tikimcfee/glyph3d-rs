//! Platform-neutral display topology layer for `g3d-desk`.
//!
//! Owns the pure 2D grid [`layout_solver`], the single GPU-free [`DisplayController`] authority
//! inside `g3d-desk serve`, the pluggable [`DisplayBackend`] trait, and the anonymous-socketpair
//! worker control channel ([`ipc`]).

pub mod controller;
pub mod ipc;
pub mod layout_solver;
pub mod types;

pub use controller::DisplayController;
pub use ipc::serve_worker_display_ipc;
#[cfg(target_os = "linux")]
pub use ipc::WorkerDisplayClient;
#[cfg(target_os = "linux")]
pub use layout_solver::filter_physical_streams;
#[cfg(not(target_os = "linux"))]
pub use types::NoopDisplayBackend;
pub use types::VirtualSlotId;
#[cfg(target_os = "linux")]
pub use types::{
    is_virtual_output_name, CompositorOutput, DisplayBackend, OutputKind, OutputPatch,
};
