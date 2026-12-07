//! The terminal wall's shell, lifted out of `native/src/wall/`: [`app`] (the winit event loop
//! joining `Wall`, the terminals, the renderer and the control socket; [`app::run`] opens the
//! wall), [`window`] (the window's lifecycle and placement), [`script`] (the `app.*` synthetic
//! input verbs), [`keys`], [`perf`], [`latency`], [`run_mode`], [`focus_publish`],
//! [`wake`], and, under `egui-ui`, [`agents_panel`] (the Agent View panel bridge for
//! `WallAgents`). Depends on no engine.

#[cfg(feature = "egui-ui")]
pub mod agents_panel;
pub mod app;
pub mod config_watch;
pub mod focus_publish;
pub mod keys;
pub mod latency;
pub mod os_events;
pub mod perf;
pub mod run_mode;
pub mod script;
pub mod wake;
pub mod window;
