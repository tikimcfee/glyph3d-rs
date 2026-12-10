//! [`WallAgents`] tests, by area, against an in-process fake bus (`crate::fake_bus`).

use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};

use wall_core::wall::{TerminalAppeared, WallOptions as RulesOptions};

use super::*;

mod control;
mod feed;
mod new_agent;
mod practice;
mod projection;
mod slices;
mod support;
mod verbs;
mod views;
mod visibility;

use support::*;
