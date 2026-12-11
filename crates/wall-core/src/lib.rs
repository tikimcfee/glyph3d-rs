//! The wall's model: terminals on an infinite canvas, and the rules that
//! place, group, split, snap, focus and name them, with no window and no
//! renderer (`out/WALL-PLAN-2026-11-26.md`, work package E).
//!
//! Each module is a port of one module of the JS wall (`wall/` in
//! glyph3d-js), named in its header, with that module's tests ported beside
//! it. Numbers are `f64` throughout, as they are in the JS, so a ported
//! test compares the same values.
//!
//! World space is the JS wall's: units are world units, **y is up**, and a
//! rectangle is its min and max corners ([`geom::Rect`]).

pub mod geom;
pub mod input;

pub mod agent_view;
pub mod agent_views;
pub mod arrange;
pub mod bundle;
pub mod bus;
pub mod camera;
pub mod chord;
pub mod clips;
pub mod commands;
pub mod config;
pub mod conn;
pub mod desktop;
pub mod desktop_view;
pub mod dock;
pub mod fleet;
pub mod focus_publish;
pub mod fullscreen;
pub mod graph;
pub mod groups;
pub mod history;
pub mod import;
pub mod keymap;
pub mod labels;
pub mod layout;
pub mod links;
pub mod live_config;
pub mod menu;
pub mod model;
pub mod mouse;
pub mod names;
pub mod new_agent;
pub mod palette;
pub mod pointer;
pub mod practice;
pub mod router;
pub mod run_mode;
pub mod scroll;
pub mod selection;
pub mod settings;
pub mod sidebar;
pub mod snap;
pub mod split;
pub mod status;
pub mod store;
pub mod strips;
pub mod team_chips;
pub mod teams;
pub mod views;
pub mod wall;
