//! [`WallAgents`] tests, by area, against an in-process fake bus (`crate::fake_bus`).

use wall_core::wall::{TerminalAppeared, WallOptions as RulesOptions};

use super::*;

mod feed;
mod focus_control;
mod new_agent;
mod practice;
mod projection;
mod slices;
mod support;
mod verbs;
mod views;
mod visibility;

use support::*;
