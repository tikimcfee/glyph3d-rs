//! Phase-gated HUD canvas helpers (`HookKind::Hud`) and 3D spatial window arrangement
//! helpers (`HookKind::Arrange`).

use glyph_ui::{
    plugin_wire::{
        MAX_PLUGIN_CANVAS_PX, MAX_PLUGIN_FONT_PX, MAX_PLUGIN_HIT_BOXES, MAX_PLUGIN_HIT_ID_BYTES,
        MAX_PLUGIN_RECTS, MAX_PLUGIN_TEXTS, MAX_PLUGIN_TEXT_RUN_BYTES, MAX_PLUGIN_TOTAL_TEXT_BYTES,
        MAX_PLUGIN_Z_ABS, MIN_PLUGIN_FONT_PX,
    },
    UiDrawList, UiHitBox, UiRect, UiText,
};

use crate::abi::{sanitize_color, sanitize_finite, truncate_utf8, HookKind};
use crate::ctx::{window_count, window_info, LiveCtx};
use crate::snapshots::{PoseOverride, WindowPoseInfo};
use crate::Host;

/// HUD draw list produced by one program during `HookKind::Hud`.
#[derive(Clone, Debug)]
pub struct HudOutput {
    pub origin: [f32; 2],
    pub draw_list: UiDrawList,
    next_z: f32,
    total_text_bytes: usize,
}

impl Default for HudOutput {
    fn default() -> Self {
        Self {
            origin: [16.0, 48.0],
            draw_list: UiDrawList::new(0.0, 0.0),
            next_z: 0.0,
            total_text_bytes: 0,
        }
    }
}

impl HudOutput {
    fn alloc_z(&mut self) -> f32 {
        let z = self.next_z.min(MAX_PLUGIN_Z_ABS - 1.0);
        self.next_z = (self.next_z + 0.001).min(MAX_PLUGIN_Z_ABS - 1.0);
        z
    }
}

// ---------------------------------------------------------------------------
// Phase-gated HUD Canvas helpers (`HookKind::Hud` only; out-of-phase cleanly no-op)
// ---------------------------------------------------------------------------

/// Set the HUD card's screen-space origin `(x, y)` and local canvas size `(width, height)`.
/// No-op outside `HookKind::Hud`.
pub fn canvas_card(h: Host<LiveCtx>, x: f32, y: f32, width: f32, height: f32) {
    let _ = h.with(|c| {
        if c.phase != HookKind::Hud {
            return;
        }
        c.hud.origin = [
            sanitize_finite(x, 0.0).clamp(-MAX_PLUGIN_CANVAS_PX, MAX_PLUGIN_CANVAS_PX),
            sanitize_finite(y, 0.0).clamp(-MAX_PLUGIN_CANVAS_PX, MAX_PLUGIN_CANVAS_PX),
        ];
        c.hud.draw_list.size = (
            sanitize_finite(width, 0.0).clamp(0.0, MAX_PLUGIN_CANVAS_PX),
            sanitize_finite(height, 0.0).clamp(0.0, MAX_PLUGIN_CANVAS_PX),
        );
    });
}

/// Push an SDF rounded/bordered rectangle in card-local logical pixels.
/// No-op outside `HookKind::Hud`.
#[expect(
    clippy::too_many_arguments,
    reason = "flat scalar guest API avoids constructing nested struct types across Relax sandbox boundary"
)]
pub fn canvas_rect(
    h: Host<LiveCtx>,
    x: f32,
    y: f32,
    w: f32,
    h_px: f32,
    fill: [f32; 4],
    border: [f32; 4],
    border_w: f32,
    radius: f32,
) {
    let _ = h.with(|c| {
        if c.phase != HookKind::Hud || c.hud.draw_list.rects.len() >= MAX_PLUGIN_RECTS {
            return;
        }
        let z = c.hud.alloc_z();
        let rw = sanitize_finite(w, 0.0).clamp(0.0, MAX_PLUGIN_CANVAS_PX);
        let rh = sanitize_finite(h_px, 0.0).clamp(0.0, MAX_PLUGIN_CANVAS_PX);
        c.hud.draw_list.rects.push(UiRect {
            rect: [
                sanitize_finite(x, 0.0).clamp(-MAX_PLUGIN_CANVAS_PX, MAX_PLUGIN_CANVAS_PX),
                sanitize_finite(y, 0.0).clamp(-MAX_PLUGIN_CANVAS_PX, MAX_PLUGIN_CANVAS_PX),
                rw,
                rh,
            ],
            fill: sanitize_color(fill),
            border: sanitize_color(border),
            border_width: sanitize_finite(border_w, 0.0).clamp(0.0, MAX_PLUGIN_CANVAS_PX),
            radius: sanitize_finite(radius, 0.0).clamp(0.0, MAX_PLUGIN_CANVAS_PX),
            corners: 0,
            z,
        });
    });
}

/// Push a Slug text run in card-local logical pixels. No-op outside `HookKind::Hud`.
pub fn canvas_text(h: Host<LiveCtx>, x: f32, y: f32, s: &str, font_px: f32, color: [f32; 4]) {
    canvas_text_inner(h, x, y, s, font_px, None, color);
}

/// Push a Slug text run clipped to `max_width` logical pixels. No-op outside `HookKind::Hud`.
pub fn canvas_text_clipped(
    h: Host<LiveCtx>,
    x: f32,
    y: f32,
    s: &str,
    font_px: f32,
    max_width: f32,
    color: [f32; 4],
) {
    let mw = sanitize_finite(max_width, 0.0).clamp(0.0, MAX_PLUGIN_CANVAS_PX);
    canvas_text_inner(h, x, y, s, font_px, Some(mw), color);
}

fn canvas_text_inner(
    h: Host<LiveCtx>,
    x: f32,
    y: f32,
    s: &str,
    font_px: f32,
    max_width: Option<f32>,
    color: [f32; 4],
) {
    let _ = h.with(|c| {
        if c.phase != HookKind::Hud || c.hud.draw_list.texts.len() >= MAX_PLUGIN_TEXTS {
            return;
        }
        let remaining = MAX_PLUGIN_TOTAL_TEXT_BYTES.saturating_sub(c.hud.total_text_bytes);
        let budget = remaining.min(MAX_PLUGIN_TEXT_RUN_BYTES);
        if budget == 0 {
            return;
        }
        let clipped = truncate_utf8(s, budget);
        c.hud.total_text_bytes = c.hud.total_text_bytes.saturating_add(clipped.len());
        let z = c.hud.alloc_z();
        c.hud.draw_list.texts.push(UiText {
            pos: [
                sanitize_finite(x, 0.0).clamp(-MAX_PLUGIN_CANVAS_PX, MAX_PLUGIN_CANVAS_PX),
                sanitize_finite(y, 0.0).clamp(-MAX_PLUGIN_CANVAS_PX, MAX_PLUGIN_CANVAS_PX),
            ],
            text: clipped.to_owned(),
            color: sanitize_color(color),
            font_px: sanitize_finite(font_px, 14.0).clamp(MIN_PLUGIN_FONT_PX, MAX_PLUGIN_FONT_PX),
            max_width,
            z,
        });
    });
}

/// Register a clickable hit region in card-local logical pixels. No-op outside `HookKind::Hud`.
pub fn canvas_hit_box(h: Host<LiveCtx>, id: &str, x: f32, y: f32, w: f32, h_px: f32) {
    let _ = h.with(|c| {
        if c.phase != HookKind::Hud
            || c.hud.draw_list.hit_boxes.len() >= MAX_PLUGIN_HIT_BOXES
            || id.is_empty()
        {
            return;
        }
        let clipped = truncate_utf8(id, MAX_PLUGIN_HIT_ID_BYTES);
        c.hud.draw_list.hit_boxes.push(UiHitBox {
            id: clipped.to_owned(),
            rect: [
                sanitize_finite(x, 0.0).clamp(-MAX_PLUGIN_CANVAS_PX, MAX_PLUGIN_CANVAS_PX),
                sanitize_finite(y, 0.0).clamp(-MAX_PLUGIN_CANVAS_PX, MAX_PLUGIN_CANVAS_PX),
                sanitize_finite(w, 0.0).clamp(0.0, MAX_PLUGIN_CANVAS_PX),
                sanitize_finite(h_px, 0.0).clamp(0.0, MAX_PLUGIN_CANVAS_PX),
            ],
        });
    });
}

/// Convenience button: rounded rect + vertically centered label + hit box.
/// No-op outside `HookKind::Hud`.
#[expect(
    clippy::too_many_arguments,
    reason = "flat scalar guest API avoids constructing nested struct types across Relax sandbox boundary"
)]
pub fn canvas_button(
    h: Host<LiveCtx>,
    id: &str,
    x: f32,
    y: f32,
    w: f32,
    h_px: f32,
    label: &str,
    fill: [f32; 4],
    text_color: [f32; 4],
) {
    let border = [
        (fill[0] + 0.18).min(1.0),
        (fill[1] + 0.18).min(1.0),
        (fill[2] + 0.18).min(1.0),
        fill[3],
    ];
    canvas_rect(h, x, y, w, h_px, fill, border, 1.0, 6.0);
    let font_px = (h_px * 0.52).clamp(11.0, 16.0);
    let text_y = y + ((h_px - font_px).max(0.0) * 0.5);
    canvas_text_clipped(
        h,
        x + 8.0,
        text_y,
        label,
        font_px,
        (w - 16.0).max(0.0),
        text_color,
    );
    canvas_hit_box(h, id, x, y, w, h_px);
}

// ---------------------------------------------------------------------------
// Phase-gated 3D spatial window arrangement helpers (`HookKind::Arrange`)
// ---------------------------------------------------------------------------

/// Number of windows in the current pass.
pub fn pose_window_count(h: Host<LiveCtx>) -> u32 {
    window_count(h)
}

/// Read baseline placement info for window `idx` (defaulted if out of bounds).
pub fn pose_window(h: Host<LiveCtx>, idx: u32) -> WindowPoseInfo {
    window_info(h, idx)
}

/// Override window `idx`'s 3D world translation, yaw/pitch (radians), scale, and opacity.
/// Phase-gated: only mutates during `HookKind::Arrange`; cleanly no-ops in other phases.
#[expect(
    clippy::too_many_arguments,
    reason = "flat scalar guest API avoids constructing nested struct types across Relax sandbox boundary"
)]
pub fn pose_set_window(
    h: Host<LiveCtx>,
    idx: u32,
    x: f32,
    y: f32,
    z: f32,
    yaw_rad: f32,
    pitch_rad: f32,
    scale: f32,
    opacity: f32,
) {
    let _ = h.with(|c| {
        if c.phase != HookKind::Arrange {
            return;
        }
        let Some(slot) = c.pose_overrides.get_mut(idx as usize) else {
            return;
        };
        *slot = Some(PoseOverride {
            translation: [
                sanitize_finite(x, 0.0).clamp(-100_000.0, 100_000.0),
                sanitize_finite(y, 0.0).clamp(-100_000.0, 100_000.0),
                sanitize_finite(z, 0.0).clamp(-100_000.0, 100_000.0),
            ],
            euler_ypr: [
                sanitize_finite(yaw_rad, 0.0),
                sanitize_finite(pitch_rad, 0.0),
                0.0,
            ],
            scale: sanitize_finite(scale, 1.0).clamp(0.05, 8.0),
            opacity: sanitize_finite(opacity, 1.0).clamp(0.0, 1.0),
        });
    });
}
