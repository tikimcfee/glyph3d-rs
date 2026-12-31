//! First-frame-safe [`Canvas::scroll_box`], universal content-space [`ScrollInput`], and
//! layout-sync [`ScrollMetrics`].

use crate::draw::{rect_contains_pt, ScrollViewportMeta};
use crate::kit::canvas::Canvas;
use crate::kit::z;
use crate::layout::clean_non_neg;
use crate::scroll::{ScrollAnchor, ScrollState, DEFAULT_LINE_HEIGHT_PX, SCROLLBAR_GUTTER_PX};

/// Normalized pointer scroll delta using universal content-space sign (`+dy` / `+lines` ALWAYS
/// scrolls downward toward later content) and deterministic host millisecond timestamps (zero
/// `std::time::Instant`).
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum ScrollInput {
    /// Continuous logical-pixel trackpad scroll (`+dy` = scroll downward through content).
    Pixel(f32),
    /// Discrete mouse-wheel notches (`+lines` = scroll downward through content) at host
    /// monotonic `now_ms`.
    Line { lines: f32, now_ms: u64 },
}

impl ScrollInput {
    /// Apply this scroll delta to `state`, automatically flipping sign for
    /// [`ScrollAnchor::Bottom`] so `+dy` / `+lines` always scrolls downward toward later content.
    pub fn apply_to(&self, state: &mut ScrollState) -> bool {
        let sign = match state.anchor() {
            ScrollAnchor::Top => 1.0,
            ScrollAnchor::Bottom => -1.0,
        };
        match *self {
            Self::Pixel(dy) => state.on_pixel_delta(dy * sign),
            Self::Line { lines, now_ms } => state.on_line_delta_ms(lines * sign, now_ms),
        }
    }

    /// Convert either pixel or discrete-line scroll input into approximate notch units
    /// (`+` = scroll down, `-` = scroll up) for parameter controls such as knobs and sliders.
    #[must_use]
    pub fn notch_delta(&self) -> f32 {
        match *self {
            Self::Pixel(dy) if dy.is_finite() => dy / DEFAULT_LINE_HEIGHT_PX,
            Self::Line { lines, .. } if lines.is_finite() => lines,
            _ => 0.0,
        }
    }
}

/// Recorded viewport bounds and measured content height returned by [`Canvas::scroll_box`].
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct ScrollMetrics {
    pub viewport: [f32; 4],
    pub content_h: f32,
}

impl ScrollMetrics {
    /// Whether surface-local `(x, y)` falls inside this scroll viewport.
    #[inline]
    #[must_use]
    pub fn contains(&self, x: f32, y: f32) -> bool {
        rect_contains_pt(self.viewport, x, y)
    }

    /// Synchronize measured bounds onto `state` inside `GlyphApp::sync_layout`.
    pub fn sync(&self, state: &mut ScrollState) {
        state.set_bounds(self.content_h, self.viewport[3]);
    }
}

/// Live scroll geometry passed into [`Canvas::scroll_box`] closures.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct ScrollView {
    /// Viewport rect with [`SCROLLBAR_GUTTER_PX`] reserved on the right when overflowing.
    pub content_rect: [f32; 4],
    /// Live visible top in content coordinates (`scroll.live_view_top_px(content_h, viewport_h)`).
    pub view_top: f32,
    /// Surface-local Y coordinate corresponding to content `y = 0.0` (`viewport[1] - view_top`).
    pub y_origin: f32,
    pub clip_top: f32,
    pub clip_bottom: f32,
    pub overflows: bool,
}

impl ScrollView {
    /// Whether an item occupying surface-local `[y, y + h]` intersects the visible clip band.
    #[inline]
    #[must_use]
    pub fn is_visible(&self, y: f32, h: f32) -> bool {
        y + h >= self.clip_top && y <= self.clip_bottom
    }
}

/// Measure width-dependent variable-height content cleanly: measures at `viewport[2]`, and
/// re-measures at `viewport[2] - SCROLLBAR_GUTTER_PX` only if the content overflows vertically.
#[must_use]
pub fn resolve_content_height(viewport: [f32; 4], mut measure: impl FnMut(f32) -> f32) -> f32 {
    let vw = clean_non_neg(viewport[2]);
    let vh = clean_non_neg(viewport[3]);
    if vw <= 0.0 {
        return 0.0;
    }
    let full_h = clean_non_neg(measure(vw));
    if full_h > vh + 0.5 {
        clean_non_neg(measure((vw - SCROLLBAR_GUTTER_PX).max(0.0)))
    } else {
        full_h
    }
}

impl Canvas<'_> {
    /// Draw a GPU-clipped scrollable region using [`ScrollState::live_view_top_px`] so top- and
    /// bottom-anchored content renders at the right position on Frame 1 under 0 Hz idle.
    pub fn scroll_box<F>(
        &mut self,
        viewport: [f32; 4],
        content_h: f32,
        scroll: &ScrollState,
        body: F,
    ) -> ScrollMetrics
    where
        F: FnOnce(&mut Canvas<'_>, ScrollView),
    {
        self.scroll_box_with_id(None, viewport, content_h, scroll, body)
    }

    /// Scrollable region that also attaches [`ScrollViewportMeta`] when `scroll_id` is `Some` and
    /// `self.caps().render.local_scroll_physics` is granted by the host.
    pub fn scroll_box_with_id<F>(
        &mut self,
        scroll_id: Option<u32>,
        viewport: [f32; 4],
        content_h: f32,
        scroll: &ScrollState,
        body: F,
    ) -> ScrollMetrics
    where
        F: FnOnce(&mut Canvas<'_>, ScrollView),
    {
        let content_h = clean_non_neg(content_h);
        if viewport.iter().any(|v| !v.is_finite()) || viewport[2] <= 0.0 || viewport[3] <= 0.0 {
            return ScrollMetrics {
                viewport: [0.0; 4],
                content_h,
            };
        }
        let overflows = content_h > viewport[3] + 0.5;
        let content_w = if overflows {
            (viewport[2] - SCROLLBAR_GUTTER_PX).max(0.0)
        } else {
            viewport[2]
        };
        let view_top = scroll.live_view_top_px(content_h, viewport[3]);
        let sv = ScrollView {
            content_rect: [viewport[0], viewport[1], content_w, viewport[3]],
            view_top,
            y_origin: viewport[1] - view_top,
            clip_top: viewport[1],
            clip_bottom: viewport[1] + viewport[3],
            overflows,
        };
        let scroll_meta = if self.caps().render.local_scroll_physics {
            scroll_id.map(|id| ScrollViewportMeta {
                scroll_id: id,
                committed_offset: [0.0, view_top],
                content_size: [content_w, content_h],
                prebuffer_px: [0.0, 0.0],
                axes: 2,
            })
        } else {
            None
        };

        let _ = self.with_clip_meta(viewport, 64, 64, scroll_meta, |c| body(c, sv));
        if overflows {
            self.paint_scrollbar(viewport, content_h, view_top, z::SCROLLBAR);
        }
        ScrollMetrics {
            viewport,
            content_h,
        }
    }
}
