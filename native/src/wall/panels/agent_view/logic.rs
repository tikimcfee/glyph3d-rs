//! Pure metrics, placement math, status classification, and per-card UI state (no `egui`).

use std::collections::{BTreeMap, BTreeSet};

use wall_core::agent_view::pick_agent_side;
use wall_core::agent_views::{AgentViewDescriptor, VisibleScreenPlacement};
use wall_core::config::AgentSide;
use wall_core::geom::{Point as CorePoint, Rect as CoreRect};

/// How far into a card its outer edge (the one away from its terminal)
/// takes a resize drag.
pub(super) const EDGE_GRIP_PX: f32 = 4.0;

/// Coordinate space of [`VisibleScreenPlacement`] values supplied in [`super::AgentViewPanelInput`].
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum PlacementUnits {
    /// Coordinates and `scale` are already in egui logical points (matching browser CSS pixels).
    #[default]
    Points,
    /// Coordinates and `scale` were computed in physical framebuffer pixels and are divided by
    /// `ctx.pixels_per_point()` before placing egui areas.
    PhysicalPixels,
}

/// Per-card view state retained across frames by the caller.
#[derive(Clone, Debug)]
pub struct CardUiState {
    /// Whether the collapsible grouped category filter drawer is open.
    pub menu_open: bool,
    /// Group/subgroup IDs folded inside the category filter drawer.
    pub folded_groups: BTreeSet<String>,
    /// Whether the event scroll area is pinned to its live bottom tail.
    pub stick_bottom: bool,
    /// Unread live rows accumulated locally while `!stick_bottom`.
    pub local_unread: usize,
    pub(super) last_host_stick_bottom: Option<bool>,
    pub(super) last_session_id: Option<String>,
    pub(super) last_row_count: usize,
    pub(super) last_total_count: usize,
    pub(super) last_tail_id: Option<String>,
    pub(super) last_content_h: f32,
    pub(super) scroll_to_tail_next: bool,
}

impl Default for CardUiState {
    fn default() -> Self {
        Self {
            menu_open: false,
            folded_groups: BTreeSet::new(),
            stick_bottom: true,
            local_unread: 0,
            last_host_stick_bottom: None,
            last_session_id: None,
            last_row_count: 0,
            last_total_count: 0,
            last_tail_id: None,
            last_content_h: 0.0,
            scroll_to_tail_next: false,
        }
    }
}

#[derive(Clone, Copy)]
pub(super) struct StatusSpec {
    pub(super) rgb: u32,
    pub(super) glyph: &'static str,
    pub(super) label: &'static str,
}

pub(super) fn status_spec(view: &AgentViewDescriptor) -> StatusSpec {
    if view.session_id.is_none() {
        return StatusSpec {
            rgb: 0xf0b089,
            glyph: "⚠",
            label: "no session",
        };
    }
    let raw = view
        .session
        .as_ref()
        .map(|s| s.status.as_str())
        .filter(|s| !s.is_empty())
        .unwrap_or(if view.following { "idle" } else { "unknown" });
    match raw {
        "processing" => StatusSpec {
            rgb: 0x6ee7a0,
            glyph: "●",
            label: "processing",
        },
        "waiting" => StatusSpec {
            rgb: 0xfbbf24,
            glyph: "●",
            label: "waiting for you",
        },
        "idle" => StatusSpec {
            rgb: 0x60a5fa,
            glyph: "●",
            label: "idle",
        },
        "error" => StatusSpec {
            rgb: 0xf87171,
            glyph: "●",
            label: "error",
        },
        "ended" => StatusSpec {
            rgb: 0x6b7383,
            glyph: "○",
            label: "ended",
        },
        _ => StatusSpec {
            rgb: 0x7c8596,
            glyph: "◌",
            label: "unknown",
        },
    }
}

#[derive(Clone, Copy)]
pub(super) struct CardMetrics {
    pub(super) s: f32,
    pub(super) hairline: f32,
    pub(super) header_h: f32,
    pub(super) toolbar_h: f32,
    pub(super) chips_h: f32,
    pub(super) row_h: f32,
    pub(super) follow_h: f32,
    pub(super) font_header: f32,
    pub(super) font_body: f32,
    pub(super) font_code: f32,
    pub(super) font_small: f32,
    pub(super) font_tiny: f32,
}

impl CardMetrics {
    pub(super) fn for_scale(scale: f32, hairline_px: u32) -> Self {
        let s = scale.clamp(0.5, 4.0);
        let hairline = ((hairline_px as f32) * s).max(1.0);
        Self {
            s,
            hairline,
            header_h: (22.0 * s).max(14.0),
            toolbar_h: (24.0 * s).max(15.0),
            chips_h: (22.0 * s).max(14.0),
            row_h: (19.0 * s).max(13.0),
            follow_h: (19.0 * s).max(13.0),
            font_header: (10.5 * s).max(6.8),
            font_body: (10.5 * s).max(6.8),
            font_code: (10.0 * s).max(6.5),
            font_small: (9.5 * s).max(6.2),
            font_tiny: (8.5 * s).max(6.0),
        }
    }
}

pub(super) fn sum_counts(counts: &BTreeMap<String, usize>, ids: &[&str]) -> usize {
    ids.iter()
        .map(|cid| counts.get(*cid).copied().unwrap_or(0))
        .sum()
}

pub(super) fn placement_rect_dims(
    p: &VisibleScreenPlacement,
    units: PlacementUnits,
    ppp: f32,
) -> (f32, f32, f32, f32, f32, bool) {
    let inv = match units {
        PlacementUnits::Points => 1.0,
        PlacementUnits::PhysicalPixels => 1.0 / ppp.max(0.5),
    };
    let left = (p.left as f32) * inv;
    let top = (p.top as f32) * inv;
    let width = ((p.width as f32) * inv).max(if p.badge_mode { 28.0 } else { 8.0 });
    let height = ((p.height as f32) * inv).max(if p.badge_mode { 18.0 } else { 8.0 });
    let scale = (p.scale as f32) * inv;
    let badge_mode = p.badge_mode || (11.0 * scale < 7.2);
    (left, top, width, height, scale, badge_mode)
}

pub(super) fn pick_side_for_screen_box(
    min_x: f32,
    min_y: f32,
    max_x: f32,
    max_y: f32,
    pointer_x: f32,
    pointer_y: f32,
) -> AgentSide {
    // Flip Y around 0 (`world_y = -screen_y`) so `top` (`pointer.y < rect.top()`) maps to `max_y`.
    let world_rect = CoreRect {
        min_x: f64::from(min_x),
        max_x: f64::from(max_x),
        min_y: -f64::from(max_y),
        max_y: -f64::from(min_y),
    };
    let world_pt = CorePoint::new(f64::from(pointer_x), -f64::from(pointer_y));
    pick_agent_side(world_rect, world_pt)
}
