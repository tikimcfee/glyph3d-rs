//! Host-side Stage dock sidebar configuration, WM layer synchronization, open-surface enumeration,
//! and pointer interaction controller (resize-edge drag, left/right move drag, scroll, and clicks).

mod actions;
mod config;
mod controller;
mod pointer;
mod surfaces;

#[cfg(test)]
mod tests;

pub use self::actions::*;
pub use self::config::*;
pub use self::controller::*;
pub use self::pointer::dock_hit_at;
pub use self::surfaces::*;

#[cfg(test)]
use self::controller::DOCK_SURFACE_WHEEL_PX;
