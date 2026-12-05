//! The terminal wall's `rmuxai` integration: [`WallAgents`] and the rest of `crates/wall-agents`,
//! re-exported so `crate::wall::agents::X` keeps resolving, plus the two parts that stay with the
//! wall's host: the egui Agent View panel bridge ([`WallAgentsPanel`], `egui-ui`) and
//! [`options_from_launch_config`].

pub use wall_agents::*;

#[cfg(feature = "egui-ui")]
mod egui;
mod launch;

#[cfg(feature = "egui-ui")]
pub use egui::WallAgentsPanel;
pub use launch::options_from_launch_config;
