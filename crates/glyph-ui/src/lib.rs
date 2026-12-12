//! `glyph-ui` — native zero-`egui` GPU UI toolkit for `glyph3d-rs`.
//!
//! Emits pure GPU-ready [`draw::UiDrawList`] primitives (SDF shapes + Slug text + hit boxes)
//! used by both screen-space HUD layer surfaces and in-world window chrome/panels.

pub mod chrome;
pub mod draw;
pub mod layout;
pub mod theme;

pub use chrome::{
    build_minimap, build_palette, build_perf_hud, build_status_bar, build_status_bar_ext,
    build_title_bar, build_window_frame, MinimapModel, MinimapWindow, MinimapWorkspace,
    PaletteModel, PerfHudModel, StatusBarModel, TitleBarModel,
};
pub use draw::{UiDrawList, UiHitBox, UiRect, UiText};
pub use layout::{find_rect, solve_layout, Align, Edges, Flow, LayoutNode, Size, SolvedRect, Walk};
pub use theme::{Color, ThemePatch, ThemeTokens};
