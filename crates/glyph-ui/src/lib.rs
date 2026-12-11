//! `glyph-ui` — native zero-`egui` GPU UI toolkit for `glyph3d-rs`.
//!
//! Emits pure GPU-ready [`draw::UiDrawList`] primitives (SDF shapes + Slug text + hit boxes)
//! used by both screen-space HUD layer surfaces and in-world window chrome/panels.

pub mod chrome;
pub mod draw;
pub mod layout;
pub mod theme;

pub use chrome::{
    build_minimap, build_palette, build_status_bar, build_title_bar, MinimapModel, MinimapWindow,
    MinimapWorkspace, PaletteModel, StatusBarModel, TitleBarModel,
};
pub use draw::{UiDrawList, UiHitBox, UiRect, UiText};
pub use layout::{solve_layout, Align, Edges, Flow, LayoutNode, Size, SolvedRect, Walk};
pub use theme::{Color, ThemePatch, ThemeTokens};
