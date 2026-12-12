//! Canonical serialized request envelopes and output validation for hot-reloaded `glyph-ui`
//! chrome plugins (shared by `glyph-ui-live` Tier-2 `cdylib`, `glyph-host`, and future Tier-3
//! WASM modules).

use serde::{Deserialize, Serialize};

use crate::chrome::{MinimapModel, PaletteModel, PerfHudModel, StatusBarModel, TitleBarModel};
use crate::draw::UiDrawList;
use crate::theme::ThemeTokens;

/// Maximum logical canvas extent accepted from a plugin draw list (px).
pub const MAX_PLUGIN_CANVAS_PX: f32 = 16_384.0;
/// Maximum number of SDF rects accepted from one plugin invocation.
pub const MAX_PLUGIN_RECTS: usize = 4_096;
/// Maximum number of text runs accepted from one plugin invocation.
pub const MAX_PLUGIN_TEXTS: usize = 4_096;
/// Maximum number of hit boxes accepted from one plugin invocation.
pub const MAX_PLUGIN_HIT_BOXES: usize = 2_048;

/// Input payload for `OP_UI_STATUS_BAR`.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct StatusBarInput {
    pub model: StatusBarModel,
    pub width: f32,
    pub theme: ThemeTokens,
}

/// Input payload for `OP_UI_TITLE_BAR`.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct TitleBarInput {
    pub model: TitleBarModel,
    pub width: f32,
    pub theme: ThemeTokens,
}

/// Input payload for `OP_UI_MINIMAP`.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct MinimapInput {
    pub model: MinimapModel,
    pub size: (f32, f32),
    pub theme: ThemeTokens,
}

/// Input payload for `OP_UI_PALETTE`.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct PaletteInput {
    pub model: PaletteModel,
    pub size: (f32, f32),
    pub theme: ThemeTokens,
}

/// Input payload for `OP_UI_PERF_HUD`.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct PerfHudInput {
    pub model: PerfHudModel,
    pub output_size: (f32, f32),
    pub theme: ThemeTokens,
}

/// Input payload for `OP_UI_WINDOW_FRAME`.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct WindowFrameInput {
    pub width: f32,
    pub height: f32,
    pub focused: bool,
    pub urgent: bool,
    pub theme: ThemeTokens,
}

/// Validate a [`UiDrawList`] produced by an external plugin or template before handing it to the
/// compositor: rejects non-finite numbers, negative sizes, and runaway primitive counts.
pub fn validate_draw_list(dl: &UiDrawList) -> Result<(), String> {
    let (w, h) = dl.size;
    if !w.is_finite()
        || !h.is_finite()
        || w < 0.0
        || h < 0.0
        || w > MAX_PLUGIN_CANVAS_PX
        || h > MAX_PLUGIN_CANVAS_PX
    {
        return Err(format!("invalid UiDrawList canvas size ({w}, {h})"));
    }
    if dl.rects.len() > MAX_PLUGIN_RECTS {
        return Err(format!(
            "UiDrawList rect count {} exceeds cap {}",
            dl.rects.len(),
            MAX_PLUGIN_RECTS
        ));
    }
    if dl.texts.len() > MAX_PLUGIN_TEXTS {
        return Err(format!(
            "UiDrawList text count {} exceeds cap {}",
            dl.texts.len(),
            MAX_PLUGIN_TEXTS
        ));
    }
    if dl.hit_boxes.len() > MAX_PLUGIN_HIT_BOXES {
        return Err(format!(
            "UiDrawList hit_box count {} exceeds cap {}",
            dl.hit_boxes.len(),
            MAX_PLUGIN_HIT_BOXES
        ));
    }
    for (idx, r) in dl.rects.iter().enumerate() {
        if r.rect.iter().any(|v| !v.is_finite()) || r.rect[2] < 0.0 || r.rect[3] < 0.0 {
            return Err(format!("rect[{idx}] has invalid geometry {:?}", r.rect));
        }
        if r.fill.iter().any(|v| !v.is_finite()) || r.border.iter().any(|v| !v.is_finite()) {
            return Err(format!("rect[{idx}] has non-finite color"));
        }
        if !r.radius.is_finite()
            || r.radius < 0.0
            || !r.border_width.is_finite()
            || r.border_width < 0.0
            || !r.z.is_finite()
        {
            return Err(format!("rect[{idx}] has invalid radius/border_width/z"));
        }
    }
    for (idx, t) in dl.texts.iter().enumerate() {
        if !t.pos[0].is_finite()
            || !t.pos[1].is_finite()
            || !t.font_px.is_finite()
            || t.font_px <= 0.0
            || !t.z.is_finite()
            || t.color.iter().any(|v| !v.is_finite())
        {
            return Err(format!("text[{idx}] has invalid pos/font_px/z/color"));
        }
        if let Some(mw) = t.max_width {
            if !mw.is_finite() || mw < 0.0 {
                return Err(format!("text[{idx}] has invalid max_width {mw}"));
            }
        }
    }
    for (idx, h) in dl.hit_boxes.iter().enumerate() {
        if h.rect.iter().any(|v| !v.is_finite()) || h.rect[2] < 0.0 || h.rect[3] < 0.0 {
            return Err(format!("hit_box[{idx}] has invalid geometry {:?}", h.rect));
        }
    }
    Ok(())
}
