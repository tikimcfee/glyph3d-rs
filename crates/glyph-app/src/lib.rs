//! `glyph-app` — thin standalone native GPU host crate for [`GlyphApp`] and [`AppSurface`].
//!
//! Features:
//! - `default = ["windowed", "cli"]`
//! - `windowed`: enables `winit 0.30` + `wgpu 30` + `StageCompositor` live windowing and headless
//!   `--capture` PNG rendering ([`renderer`], [`runner`]).
//! - `cli`: enables `clap::Args` derive on [`HostCliArgs`].
//! - `--no-default-features`: compiles cleanly headlessly with zero GPU or display dependencies,
//!   exposing [`AppTestHarness`], [`FocusPoller`], [`ConfigFileWatch`], [`prefs`],
//!   [`theme_watch`], and [`cli`].

pub mod cli;
#[cfg(all(feature = "windowed", unix))]
pub mod embed;
pub mod harness;
pub mod prefs;
#[cfg(feature = "windowed")]
pub mod renderer;
#[cfg(feature = "windowed")]
pub mod runner;
pub mod theme_watch;
pub mod workers;

pub use cli::{parse_window_size, EmbedTarget, HostCliArgs, STAGE_SURFACE_SOCKET_ENV};
pub use harness::AppTestHarness;
pub use prefs::{
    app_prefs_path, desktop_stage_config_path, expand_tilde, load_app_prefs, load_app_prefs_from,
    save_app_prefs, save_app_prefs_to, AppPrefs, DESKTOP_THEME_PATH_ENV,
};
#[cfg(feature = "windowed")]
pub use renderer::{
    discover_font_dirs, font_metrics_snapshot, load_ui_font, render_capture_to_png,
    resolve_effective_font, RenderOutcome, WindowRenderer, MAX_ACQUIRE_RETRIES,
};
#[cfg(feature = "windowed")]
pub use runner::{run, run_surface};
pub use theme_watch::{
    load_desktop_theme_or_default, read_desktop_theme_file, DesktopThemeWatcher,
    MAX_WATCHED_FILE_BYTES,
};
pub use workers::{ConfigFileWatch, FileStamp, FocusPoller, MIN_POLL_INTERVAL};

// Re-export core authoring & surface contracts so app crates need minimal imports.
pub use glyph_ui::kit::{
    DragEvent, DragPhase, EventSink, GlyphApp, HostCtx, KeyInput, KeyMods, KeyOutcome, KitSurface,
    PollerControl, ScrollInput,
};
pub use glyph_ui::surface::{
    AppSurface, SurfaceAction, SurfaceDescriptor, SurfaceEnv, SurfaceEvent, SurfaceFrame,
    SurfaceStep, WakeHandle, WakeRequest,
};
