//! [`WallAgents`] tests, by area; most drive a stub `agent` CLI.

use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};

use wall_core::model::WallEffect;
use wall_core::wall::{TerminalAppeared, WallOptions as RulesOptions};

use super::*;

mod feed;
mod projection;
mod slices;
mod support;
mod verbs;
mod views;
mod visibility;

use support::*;
