//! Native chrome surface builders (window titlebar, minimap, command palette, perf HUD, and
//! empty-viewport cue).
//!
//! Every surface emits pure GPU-ready [`UiDrawList`](crate::draw::UiDrawList) primitives (SDF
//! rects, Slug text runs, and interactive [`UiHitBox`](crate::draw::UiHitBox) regions) bounded to
//! the canvas.

mod empty_cue;
mod minimap;
mod perf_hud;
mod title_bar;

#[cfg(test)]
mod tests;

pub use crate::palette::{build_palette, palette_height_for_rows, PaletteEntry, PaletteModel};
pub use empty_cue::{
    build_empty_viewport_cue, EmptyViewportCueModel, EMPTY_VIEWPORT_SPAWN_AGENT_HIT_ID,
    EMPTY_VIEWPORT_SPAWN_HIT_ID,
};
pub use minimap::{
    build_minimap, build_minimap_into, MinimapModel, MinimapWindow, MinimapWorkspace,
};
pub use perf_hud::{build_perf_hud, build_perf_hud_into, PerfHudModel, PERF_HUD_WIDTH};
pub use title_bar::{
    build_title_bar, build_title_bar_into, TitleBarModel, TitleBarZLayer, TitleBarZPopout,
    TITLEBAR_ZCHAT_HIT_PREFIX, TITLEBAR_ZLAYER_HIT_PREFIX, TITLEBAR_ZPOP_HIT_PREFIX,
    TITLEBAR_ZRESTACK_HIT_PREFIX,
};
