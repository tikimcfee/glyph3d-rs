//! Canonical serialized request envelopes and output validation for hot-reloaded `glyph-ui`
//! chrome plugins, shared by the `glyph-ui-live` `cdylib` and `glyph-host`.

use serde::{Deserialize, Serialize};

use crate::chrome::{MinimapModel, PerfHudModel, TitleBarModel};
use crate::draw::{
    ScrollViewportMeta, UiCustomPass, UiDrawList, UiRect, UiShadow, UiText, UiTextFx,
};
use crate::palette::PaletteModel;
use crate::surface::SurfaceFrame;
use crate::theme::ThemeTokens;

/// Maximum logical canvas extent accepted from a plugin draw list (px).
pub const MAX_PLUGIN_CANVAS_PX: f32 = 16_384.0;
/// Maximum absolute coordinate / size / radius / border / max_width magnitude (prevents f32
/// overflow to `Inf`/`NaN` in `glyph-compose` rect/center math).
pub const MAX_PLUGIN_COORD_PX: f32 = MAX_PLUGIN_CANVAS_PX * 4.0;
/// Maximum absolute local sub-layer `z` accepted from a plugin or template draw list.
pub const MAX_PLUGIN_Z_ABS: f32 = 4_000.0;
/// Minimum font size accepted from a plugin or template draw list (prevents near-zero advance
/// underflow bypassing `max_width` clipping in `glyph-compose`).
pub const MIN_PLUGIN_FONT_PX: f32 = 4.0;
/// Maximum font size accepted from a plugin or template draw list (matches `MAX_THEME_FONT_PX`).
pub const MAX_PLUGIN_FONT_PX: f32 = 256.0;
/// Maximum number of SDF rects (shadows included) accepted from one plugin invocation.
pub const MAX_PLUGIN_RECTS: usize = 4_096;
/// Maximum number of text runs accepted from one plugin invocation.
pub const MAX_PLUGIN_TEXTS: usize = 4_096;
/// Maximum UTF-8 byte length of a single [`crate::draw::UiText::text`] run.
pub const MAX_PLUGIN_TEXT_RUN_BYTES: usize = 4_096;
/// Maximum summed UTF-8 byte length across all [`crate::draw::UiText::text`] runs in one draw list.
pub const MAX_PLUGIN_TOTAL_TEXT_BYTES: usize = 65_536;
/// Maximum number of hit boxes accepted from one plugin invocation.
pub const MAX_PLUGIN_HIT_BOXES: usize = 2_048;
/// Maximum number of GPU-clipped scroll regions accepted from one plugin invocation.
pub const MAX_PLUGIN_CLIPS: usize = 64;
/// Maximum byte length of a [`crate::draw::UiHitBox::id`].
pub const MAX_PLUGIN_HIT_ID_BYTES: usize = 256;
/// Valid corner bitmask (`0` = all corners, bits `1=BL, 2=BR, 4=TR, 8=TL`).
pub const MAX_PLUGIN_CORNER_MASK: u32 = 0b1111;
/// Maximum number of distinct `(dilate_px, softness, gamma)` [`UiTextFx`] tuples per frame.
pub const MAX_TEXT_FX_TUPLES_PER_FRAME: usize = 8;
/// Maximum number of [`UiCustomPass`] entries accepted per frame (`main + overlay` combined).
pub const MAX_CUSTOM_PASSES_PER_FRAME: usize = 8;
/// Maximum number of declarative `fallback_rects` inside one [`UiCustomPass`].
pub const MAX_CUSTOM_PASS_FALLBACK_RECTS: usize = 4;
/// Maximum valid [`crate::draw::ShaderId`] value (`1..=65_535`; `0` reserved).
pub const MAX_CUSTOM_SHADER_ID: u32 = 65_535;

/// Input payload for `OP_UI_TITLE_BAR`.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct TitleBarInput {
    pub model: TitleBarModel,
    pub width: f32,
    pub theme: ThemeTokens,
}

/// Borrowing encoder matching [`TitleBarInput`] field for field (avoids cloning models on host).
#[derive(Serialize)]
pub struct TitleBarInputRef<'a> {
    pub model: &'a TitleBarModel,
    pub width: f32,
    pub theme: &'a ThemeTokens,
}

/// Input payload for `OP_UI_MINIMAP`.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct MinimapInput {
    pub model: MinimapModel,
    pub size: (f32, f32),
    pub theme: ThemeTokens,
}

/// Borrowing encoder matching [`MinimapInput`] field for field.
#[derive(Serialize)]
pub struct MinimapInputRef<'a> {
    pub model: &'a MinimapModel,
    pub size: (f32, f32),
    pub theme: &'a ThemeTokens,
}

/// Input payload for `OP_UI_PALETTE`.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct PaletteInput {
    pub model: PaletteModel,
    pub size: (f32, f32),
    pub theme: ThemeTokens,
}

/// Borrowing encoder matching [`PaletteInput`] field for field.
#[derive(Serialize)]
pub struct PaletteInputRef<'a> {
    pub model: &'a PaletteModel,
    pub size: (f32, f32),
    pub theme: &'a ThemeTokens,
}

/// Input payload for `OP_UI_PERF_HUD`.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct PerfHudInput {
    pub model: PerfHudModel,
    pub output_size: (f32, f32),
    pub theme: ThemeTokens,
}

/// Borrowing encoder matching [`PerfHudInput`] field for field.
#[derive(Serialize)]
pub struct PerfHudInputRef<'a> {
    pub model: &'a PerfHudModel,
    pub output_size: (f32, f32),
    pub theme: &'a ThemeTokens,
}

fn validate_rect(r: &UiRect, label: &str) -> Result<(), String> {
    if r.rect
        .iter()
        .any(|v| !v.is_finite() || v.abs() > MAX_PLUGIN_COORD_PX)
        || r.rect[2] < 0.0
        || r.rect[3] < 0.0
    {
        return Err(format!("{label} has invalid geometry {:?}", r.rect));
    }
    if r.fill
        .iter()
        .any(|v| !v.is_finite() || *v < 0.0 || *v > 1.0)
        || r.border
            .iter()
            .any(|v| !v.is_finite() || *v < 0.0 || *v > 1.0)
    {
        return Err(format!("{label} has out-of-range or non-finite color"));
    }
    if !r.radius.is_finite()
        || r.radius < 0.0
        || r.radius > MAX_PLUGIN_COORD_PX
        || !r.border_width.is_finite()
        || r.border_width < 0.0
        || r.border_width > MAX_PLUGIN_COORD_PX
        || !r.z.is_finite()
        || r.z.abs() > MAX_PLUGIN_Z_ABS
    {
        return Err(format!("{label} has invalid radius/border_width/z"));
    }
    if r.corners > MAX_PLUGIN_CORNER_MASK {
        return Err(format!(
            "{label} has invalid corner mask 0x{:x} (max 0x{:x})",
            r.corners, MAX_PLUGIN_CORNER_MASK
        ));
    }
    Ok(())
}

/// A shadow is a rect without a border: the same bounds, its blur held as a border width is.
fn validate_shadow(s: &UiShadow, label: &str) -> Result<(), String> {
    validate_rect(
        &UiRect {
            rect: s.rect,
            fill: s.color,
            border: [0.0; 4],
            border_width: s.blur,
            radius: s.radius,
            corners: 0,
            z: s.z,
        },
        label,
    )
}

type FxTupleKey = (Option<u32>, Option<u32>, Option<u32>);

#[inline]
fn canon_f32_bits(v: Option<f32>) -> Option<u32> {
    v.map(|f| {
        if f == 0.0 {
            0.0_f32.to_bits()
        } else {
            f.to_bits()
        }
    })
}

#[derive(Default)]
struct FrameBudget {
    rects: usize,
    texts: usize,
    total_text_bytes: usize,
    hit_boxes: usize,
    clips: usize,
    custom_passes: usize,
    fx_tuples: [Option<FxTupleKey>; MAX_TEXT_FX_TUPLES_PER_FRAME],
    fx_tuple_count: usize,
}

impl FrameBudget {
    fn record_fx_tuple(&mut self, fx: &UiTextFx, label: &str) -> Result<(), String> {
        if fx.dilate_px.is_none() && fx.softness.is_none() && fx.gamma.is_none() {
            return Ok(());
        }
        let key = (
            canon_f32_bits(fx.dilate_px),
            canon_f32_bits(fx.softness),
            canon_f32_bits(fx.gamma),
        );
        for slot in &self.fx_tuples[..self.fx_tuple_count] {
            if *slot == Some(key) {
                return Ok(());
            }
        }
        if self.fx_tuple_count >= MAX_TEXT_FX_TUPLES_PER_FRAME {
            return Err(format!(
                "{label} distinct UiTextFx tuples exceeds cap {MAX_TEXT_FX_TUPLES_PER_FRAME}"
            ));
        }
        self.fx_tuples[self.fx_tuple_count] = Some(key);
        self.fx_tuple_count += 1;
        Ok(())
    }
}

fn validate_text_fx(fx: &UiTextFx, label: &str, budget: &mut FrameBudget) -> Result<(), String> {
    if let Some(d) = fx.dilate_px {
        if !d.is_finite() || !(-0.5..=1.5).contains(&d) {
            return Err(format!("{label}.fx.dilate_px {d} outside -0.5..=1.5"));
        }
    }
    if let Some(s) = fx.softness {
        if !s.is_finite() || !(0.8..=2.0).contains(&s) {
            return Err(format!("{label}.fx.softness {s} outside 0.8..=2.0"));
        }
    }
    if let Some(g) = fx.gamma {
        if !g.is_finite() || !(0.5..=2.5).contains(&g) {
            return Err(format!("{label}.fx.gamma {g} outside 0.5..=2.5"));
        }
    }
    if let Some([dx, dy]) = fx.offset_px {
        if !dx.is_finite()
            || !dy.is_finite()
            || !(-16.0..=16.0).contains(&dx)
            || !(-16.0..=16.0).contains(&dy)
        {
            return Err(format!(
                "{label}.fx.offset_px [{dx}, {dy}] outside -16.0..=16.0"
            ));
        }
    }
    budget.record_fx_tuple(fx, label)
}

fn validate_scroll_meta(meta: &ScrollViewportMeta, label: &str) -> Result<(), String> {
    if meta
        .committed_offset
        .iter()
        .any(|v| !v.is_finite() || v.abs() > MAX_PLUGIN_COORD_PX)
    {
        return Err(format!("{label}.scroll_meta has invalid committed_offset"));
    }
    if meta
        .content_size
        .iter()
        .any(|v| !v.is_finite() || *v < 0.0 || *v > MAX_PLUGIN_COORD_PX)
    {
        return Err(format!("{label}.scroll_meta has invalid content_size"));
    }
    if meta
        .prebuffer_px
        .iter()
        .any(|v| !v.is_finite() || *v < 0.0 || *v > MAX_PLUGIN_COORD_PX)
    {
        return Err(format!("{label}.scroll_meta has invalid prebuffer_px"));
    }
    if meta.axes > 0b11 {
        return Err(format!(
            "{label}.scroll_meta has invalid axes mask 0x{:x}",
            meta.axes
        ));
    }
    Ok(())
}

fn validate_custom_pass(
    pass: &UiCustomPass,
    label: &str,
    budget: &mut FrameBudget,
) -> Result<(), String> {
    budget.custom_passes = budget.custom_passes.saturating_add(1);
    if budget.custom_passes > MAX_CUSTOM_PASSES_PER_FRAME {
        return Err(format!(
            "UiCustomPass count {} exceeds cap {MAX_CUSTOM_PASSES_PER_FRAME}",
            budget.custom_passes
        ));
    }
    if pass.shader_id.0 == 0 || pass.shader_id.0 > MAX_CUSTOM_SHADER_ID {
        return Err(format!(
            "{label} has invalid shader_id {} (expected 1..={MAX_CUSTOM_SHADER_ID})",
            pass.shader_id.0
        ));
    }
    if pass
        .rect
        .iter()
        .any(|v| !v.is_finite() || v.abs() > MAX_PLUGIN_COORD_PX)
        || pass.rect[2] < 0.0
        || pass.rect[3] < 0.0
    {
        return Err(format!("{label} has invalid geometry {:?}", pass.rect));
    }
    if !pass.z.is_finite() || pass.z.abs() > MAX_PLUGIN_Z_ABS {
        return Err(format!("{label} has invalid z {}", pass.z));
    }
    if pass
        .params
        .iter()
        .flat_map(|row| row.iter())
        .any(|v| !v.is_finite())
    {
        return Err(format!("{label} has non-finite shader params"));
    }
    if pass.fallback_rects.len() > MAX_CUSTOM_PASS_FALLBACK_RECTS {
        return Err(format!(
            "{label} fallback_rects count {} exceeds cap {MAX_CUSTOM_PASS_FALLBACK_RECTS}",
            pass.fallback_rects.len()
        ));
    }
    for (idx, r) in pass.fallback_rects.iter().enumerate() {
        validate_rect(r, &format!("{label}.fallback_rect[{idx}]"))?;
    }
    Ok(())
}

fn validate_text(t: &UiText, label: &str, budget: &mut FrameBudget) -> Result<(), String> {
    if t.text.len() > MAX_PLUGIN_TEXT_RUN_BYTES {
        return Err(format!(
            "{label} byte length {} exceeds cap {}",
            t.text.len(),
            MAX_PLUGIN_TEXT_RUN_BYTES
        ));
    }
    budget.total_text_bytes = budget.total_text_bytes.saturating_add(t.text.len());
    if budget.total_text_bytes > MAX_PLUGIN_TOTAL_TEXT_BYTES {
        return Err(format!(
            "UiDrawList total text bytes {} exceeds cap {MAX_PLUGIN_TOTAL_TEXT_BYTES}",
            budget.total_text_bytes
        ));
    }
    if !t.pos[0].is_finite()
        || t.pos[0].abs() > MAX_PLUGIN_COORD_PX
        || !t.pos[1].is_finite()
        || t.pos[1].abs() > MAX_PLUGIN_COORD_PX
        || !t.font_px.is_finite()
        || t.font_px < MIN_PLUGIN_FONT_PX
        || t.font_px > MAX_PLUGIN_FONT_PX
        || !t.z.is_finite()
        || t.z.abs() > MAX_PLUGIN_Z_ABS
        || t.color
            .iter()
            .any(|v| !v.is_finite() || *v < 0.0 || *v > 1.0)
    {
        return Err(format!("{label} has invalid pos/font_px/z/color"));
    }
    if let Some(mw) = t.max_width {
        if !mw.is_finite() || mw < 0.0 || mw > MAX_PLUGIN_COORD_PX {
            return Err(format!("{label} has invalid max_width {mw}"));
        }
    }
    if let Some(style) = t.style {
        if !style.font_size_px.is_finite()
            || style.font_size_px < MIN_PLUGIN_FONT_PX
            || style.font_size_px > MAX_PLUGIN_FONT_PX
        {
            return Err(format!(
                "{label} has invalid style.font_size_px {}",
                style.font_size_px
            ));
        }
    }
    if let Some(fx) = &t.fx {
        validate_text_fx(fx, label, budget)?;
    }
    Ok(())
}

/// Rejects control characters and invisible/bidi/line-separator format characters in hit-box IDs.
#[inline]
pub(crate) fn is_forbidden_hit_id_char(c: char) -> bool {
    c.is_control()
        || matches!(
            c,
            '\u{200B}'..='\u{200F}'
                | '\u{2028}'
                | '\u{2029}'
                | '\u{202A}'..='\u{202E}'
                | '\u{2066}'..='\u{2069}'
                | '\u{FEFF}'
        )
}

fn validate_layer(dl: &UiDrawList, budget: &mut FrameBudget, layer: &str) -> Result<(), String> {
    let (w, h) = dl.size;
    if !w.is_finite()
        || !h.is_finite()
        || w < 0.0
        || h < 0.0
        || w > MAX_PLUGIN_CANVAS_PX
        || h > MAX_PLUGIN_CANVAS_PX
    {
        return Err(format!("invalid {layer} canvas size ({w}, {h})"));
    }
    budget.clips = budget.clips.saturating_add(dl.clips.len());
    if budget.clips > MAX_PLUGIN_CLIPS {
        return Err(format!(
            "{layer} clip count {} exceeds cap {MAX_PLUGIN_CLIPS}",
            budget.clips
        ));
    }
    let layer_rects = dl
        .rects
        .len()
        .saturating_add(dl.shadows.len())
        .saturating_add(dl.clips.iter().map(|c| c.rects.len()).sum());
    budget.rects = budget.rects.saturating_add(layer_rects);
    if budget.rects > MAX_PLUGIN_RECTS {
        return Err(format!(
            "{layer} rect count {} exceeds cap {MAX_PLUGIN_RECTS}",
            budget.rects
        ));
    }
    let layer_texts = dl
        .texts
        .len()
        .saturating_add(dl.clips.iter().map(|c| c.texts.len()).sum());
    budget.texts = budget.texts.saturating_add(layer_texts);
    if budget.texts > MAX_PLUGIN_TEXTS {
        return Err(format!(
            "{layer} text count {} exceeds cap {MAX_PLUGIN_TEXTS}",
            budget.texts
        ));
    }
    budget.hit_boxes = budget.hit_boxes.saturating_add(dl.hit_boxes.len());
    if budget.hit_boxes > MAX_PLUGIN_HIT_BOXES {
        return Err(format!(
            "{layer} hit_box count {} exceeds cap {MAX_PLUGIN_HIT_BOXES}",
            budget.hit_boxes
        ));
    }
    for (idx, r) in dl.rects.iter().enumerate() {
        validate_rect(r, &format!("{layer}.rect[{idx}]"))?;
    }
    for (idx, s) in dl.shadows.iter().enumerate() {
        validate_shadow(s, &format!("{layer}.shadow[{idx}]"))?;
    }
    for (idx, t) in dl.texts.iter().enumerate() {
        validate_text(t, &format!("{layer}.text[{idx}]"), budget)?;
    }
    for (idx, p) in dl.custom_passes.iter().enumerate() {
        validate_custom_pass(p, &format!("{layer}.custom_pass[{idx}]"), budget)?;
    }
    for (ci, clip) in dl.clips.iter().enumerate() {
        if clip
            .rect
            .iter()
            .any(|v| !v.is_finite() || v.abs() > MAX_PLUGIN_COORD_PX)
            || clip.rect[2] < 0.0
            || clip.rect[3] < 0.0
        {
            return Err(format!(
                "{layer}.clip[{ci}] has invalid geometry {:?}",
                clip.rect
            ));
        }
        if let Some(meta) = &clip.scroll_meta {
            validate_scroll_meta(meta, &format!("{layer}.clip[{ci}]"))?;
        }
        for (ri, r) in clip.rects.iter().enumerate() {
            validate_rect(r, &format!("{layer}.clip[{ci}].rect[{ri}]"))?;
        }
        for (ti, t) in clip.texts.iter().enumerate() {
            validate_text(t, &format!("{layer}.clip[{ci}].text[{ti}]"), budget)?;
        }
        for (pi, p) in clip.custom_passes.iter().enumerate() {
            validate_custom_pass(p, &format!("{layer}.clip[{ci}].custom_pass[{pi}]"), budget)?;
        }
    }
    for (idx, h) in dl.hit_boxes.iter().enumerate() {
        if h.id.is_empty() {
            return Err(format!("{layer}.hit_box[{idx}] id must not be empty"));
        }
        if h.id.len() > MAX_PLUGIN_HIT_ID_BYTES {
            return Err(format!(
                "{layer}.hit_box[{idx}] id length {} exceeds cap {MAX_PLUGIN_HIT_ID_BYTES}",
                h.id.len()
            ));
        }
        if h.id.chars().any(is_forbidden_hit_id_char) {
            return Err(format!(
                "{layer}.hit_box[{idx}] id contains non-printable control or format character"
            ));
        }
        if h.rect
            .iter()
            .any(|v| !v.is_finite() || v.abs() > MAX_PLUGIN_COORD_PX)
            || h.rect[2] < 0.0
            || h.rect[3] < 0.0
        {
            return Err(format!(
                "{layer}.hit_box[{idx}] has invalid geometry {:?}",
                h.rect
            ));
        }
    }
    Ok(())
}

/// Validate a [`UiDrawList`] produced by an external plugin or template before handing it to the
/// compositor: rejects non-finite numbers, negative sizes, and runaway primitive counts.
pub fn validate_draw_list(dl: &UiDrawList) -> Result<(), String> {
    let mut budget = FrameBudget::default();
    validate_layer(dl, &mut budget, "UiDrawList")
}

/// Validate a complete [`SurfaceFrame`] (`main` + optional `overlay`), enforcing combined
/// primitive budgets across both layers plus caps on distinct [`UiTextFx`] tuples (`<= 8`),
/// [`UiCustomPass`] entries (`<= 8`, `<= 4` `fallback_rects` each, finite params), and printable
/// non-control `UiHitBox::id` strings (`<= 256 B`).
pub fn validate_surface_frame(frame: &SurfaceFrame) -> Result<(), String> {
    if let Some(clear) = frame.clear_color {
        if clear
            .iter()
            .any(|v| !v.is_finite() || !(0.0..=1.0).contains(v))
        {
            return Err(
                "SurfaceFrame clear_color has out-of-range or non-finite channel".to_owned(),
            );
        }
    }
    let mut budget = FrameBudget::default();
    validate_layer(&frame.main, &mut budget, "main")?;
    if let Some(overlay) = &frame.overlay {
        validate_layer(overlay, &mut budget, "overlay")?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::chrome::{build_title_bar, MinimapWindow, MinimapWorkspace};
    use crate::draw::{UiHitBox, UiRect, UiText};
    use serde::de::DeserializeOwned;

    fn round_trip<T>(v: &T)
    where
        T: Serialize + DeserializeOwned + PartialEq + std::fmt::Debug,
    {
        let json = serde_json::to_string(v).expect("serialize");
        let back: T = serde_json::from_str(&json).expect("deserialize");
        assert_eq!(&back, v, "round trip through {json}");
    }

    fn title_model() -> TitleBarModel {
        TitleBarModel {
            window_id: 7,
            title: "shell".into(),
            app_id: "term".into(),
            focused: true,
            urgent: false,
            tabs: vec![(7, "shell".into(), true), (8, "build".into(), false)],
            status_badge: Some(("busy".into(), [0.2, 0.4, 0.6, 1.0])),
            leading_inset: 0.0,
            ..TitleBarModel::default()
        }
    }

    #[test]
    fn all_four_inputs_round_trip_through_json() {
        let theme = ThemeTokens::warm();
        round_trip(&TitleBarInput {
            model: title_model(),
            width: 640.5,
            theme: theme.clone(),
        });
        round_trip(&MinimapInput {
            model: MinimapModel {
                workspaces: vec![MinimapWorkspace {
                    workspace_id: 1,
                    name: "main".into(),
                    active: true,
                    view_offset: 12.5,
                    view_width: 1920.0,
                    view_height: 1080.0,
                    grid_row: 0,
                    grid_col: 0,
                    windows: vec![MinimapWindow {
                        window_id: 3,
                        rect: [0.0, 0.0, 800.0, 600.0],
                        focused: true,
                        urgent: true,
                        floating: false,
                    }],
                }],
                hovered_workspace: None,
            },
            size: (240.0, 80.0),
            theme: theme.clone(),
        });
        round_trip(&PaletteInput {
            model: PaletteModel {
                query: "spl".into(),
                entries: vec![crate::palette::PaletteEntry::Item {
                    index: 0,
                    label: "split right".into(),
                    category: "Windows & Layout".into(),
                    shortcut: "⌘D".into(),
                    glyph: String::new(),
                }],
                selected: 0,
                filtered_count: 1,
                total_count: 10,
                show_category_tags: true,
                ..PaletteModel::default()
            },
            size: (1280.0, 720.0),
            theme: theme.clone(),
        });
        round_trip(&PerfHudInput {
            model: PerfHudModel {
                fps: 59.94,
                frame_p95_ms: 16.7,
                phase_ms: vec![("compose".into(), 1.25)],
                gpu_passes_ms: vec![("world".into(), 2.5)],
                vram_used_mib: Some(512.0),
                ..PerfHudModel::default()
            },
            output_size: (2560.0, 1440.0),
            theme,
        });
    }

    #[test]
    fn input_field_names_are_the_wire_contract() {
        let v = serde_json::to_value(PerfHudInput {
            model: PerfHudModel::default(),
            output_size: (3.0, 4.0),
            theme: ThemeTokens::dark(),
        })
        .unwrap();
        assert_eq!(v["output_size"], serde_json::json!([3.0, 4.0]));
        assert!(serde_json::from_str::<TitleBarInput>(r#"{"width": 1.0}"#).is_err());
    }

    fn rect() -> UiRect {
        UiRect {
            rect: [1.0, 2.0, 30.0, 40.0],
            fill: [0.1, 0.2, 0.3, 1.0],
            border: [0.0; 4],
            border_width: 1.0,
            radius: 4.0,
            corners: 0,
            z: 0.5,
        }
    }

    fn text() -> UiText {
        UiText::plain([4.0, 5.0], "hi", [1.0; 4], 13.0, Some(100.0), 1.0)
    }

    fn shadow() -> UiShadow {
        UiShadow {
            rect: [10.0, 16.0, 120.0, 60.0],
            color: [0.0, 0.0, 0.0, 0.44],
            radius: 8.0,
            blur: 24.0,
            z: 0.04,
        }
    }

    fn valid() -> UiDrawList {
        let mut dl = UiDrawList::new(200.0, 100.0);
        dl.rects.push(rect());
        dl.texts.push(text());
        dl.hit_boxes.push(UiHitBox {
            id: "close".into(),
            rect: [0.0, 0.0, 10.0, 10.0],
        });
        dl
    }

    #[test]
    fn real_chrome_output_and_edge_values_pass() {
        validate_draw_list(&valid()).unwrap();
        validate_draw_list(&UiDrawList::new(0.0, 0.0)).unwrap();
        validate_draw_list(&UiDrawList::new(MAX_PLUGIN_CANVAS_PX, MAX_PLUGIN_CANVAS_PX)).unwrap();
        let theme = ThemeTokens::dark();
        let tb = build_title_bar(&title_model(), 640.0, &theme);
        assert!(!tb.hit_boxes.is_empty());
        validate_draw_list(&tb).unwrap();

        let mut dl = valid();
        dl.rects = vec![rect(); MAX_PLUGIN_RECTS];
        dl.texts = vec![text(); MAX_PLUGIN_TEXTS];
        dl.hit_boxes = vec![dl.hit_boxes[0].clone(); MAX_PLUGIN_HIT_BOXES];
        validate_draw_list(&dl).expect("counts at the caps are accepted");
        let mut shadowed = valid();
        shadowed.shadows.push(shadow());
        validate_draw_list(&shadowed).expect("a card's shadow is accepted");
        dl.texts[0].max_width = None;
        validate_draw_list(&dl).unwrap();
    }

    #[test]
    fn rejects_every_invalid_draw_list() {
        type Break = Box<dyn Fn(&mut UiDrawList)>;
        let cases: Vec<(&str, Break)> = vec![
            ("NaN width", Box::new(|d| d.size.0 = f32::NAN)),
            ("infinite height", Box::new(|d| d.size.1 = f32::INFINITY)),
            ("negative width", Box::new(|d| d.size.0 = -1.0)),
            ("negative height", Box::new(|d| d.size.1 = -0.5)),
            (
                "oversized width",
                Box::new(|d| d.size.0 = MAX_PLUGIN_CANVAS_PX + 1.0),
            ),
            (
                "oversized height",
                Box::new(|d| d.size.1 = MAX_PLUGIN_CANVAS_PX * 2.0),
            ),
            (
                "too many rects",
                Box::new(|d| d.rects = vec![rect(); MAX_PLUGIN_RECTS + 1]),
            ),
            (
                "too many rects and shadows",
                Box::new(|d| {
                    d.rects = vec![rect(); MAX_PLUGIN_RECTS];
                    d.shadows = vec![shadow()];
                }),
            ),
            (
                "NaN shadow x",
                Box::new(|d| {
                    d.shadows = vec![UiShadow {
                        rect: [f32::NAN, 0.0, 4.0, 4.0],
                        ..shadow()
                    }]
                }),
            ),
            (
                "out-of-range shadow color",
                Box::new(|d| {
                    d.shadows = vec![UiShadow {
                        color: [0.0, 0.0, 0.0, 2.0],
                        ..shadow()
                    }]
                }),
            ),
            (
                "infinite shadow blur",
                Box::new(|d| {
                    d.shadows = vec![UiShadow {
                        blur: f32::INFINITY,
                        ..shadow()
                    }]
                }),
            ),
            (
                "negative shadow radius",
                Box::new(|d| {
                    d.shadows = vec![UiShadow {
                        radius: -1.0,
                        ..shadow()
                    }]
                }),
            ),
            (
                "NaN shadow z",
                Box::new(|d| {
                    d.shadows = vec![UiShadow {
                        z: f32::NAN,
                        ..shadow()
                    }]
                }),
            ),
            (
                "too many texts",
                Box::new(|d| d.texts = vec![text(); MAX_PLUGIN_TEXTS + 1]),
            ),
            (
                "too many hit boxes",
                Box::new(|d| d.hit_boxes = vec![d.hit_boxes[0].clone(); MAX_PLUGIN_HIT_BOXES + 1]),
            ),
            ("NaN rect x", Box::new(|d| d.rects[0].rect[0] = f32::NAN)),
            (
                "infinite rect y",
                Box::new(|d| d.rects[0].rect[1] = f32::NEG_INFINITY),
            ),
            ("negative rect w", Box::new(|d| d.rects[0].rect[2] = -1.0)),
            ("negative rect h", Box::new(|d| d.rects[0].rect[3] = -1.0)),
            ("NaN fill", Box::new(|d| d.rects[0].fill[3] = f32::NAN)),
            (
                "NaN border color",
                Box::new(|d| d.rects[0].border[0] = f32::NAN),
            ),
            ("NaN radius", Box::new(|d| d.rects[0].radius = f32::NAN)),
            ("negative radius", Box::new(|d| d.rects[0].radius = -1.0)),
            (
                "negative border width",
                Box::new(|d| d.rects[0].border_width = -1.0),
            ),
            (
                "infinite border width",
                Box::new(|d| d.rects[0].border_width = f32::INFINITY),
            ),
            ("NaN rect z", Box::new(|d| d.rects[0].z = f32::NAN)),
            ("NaN text x", Box::new(|d| d.texts[0].pos[0] = f32::NAN)),
            (
                "infinite text y",
                Box::new(|d| d.texts[0].pos[1] = f32::INFINITY),
            ),
            ("zero font_px", Box::new(|d| d.texts[0].font_px = 0.0)),
            ("negative font_px", Box::new(|d| d.texts[0].font_px = -12.0)),
            ("NaN font_px", Box::new(|d| d.texts[0].font_px = f32::NAN)),
            ("NaN text z", Box::new(|d| d.texts[0].z = f32::NAN)),
            (
                "NaN text color",
                Box::new(|d| d.texts[0].color[1] = f32::NAN),
            ),
            (
                "negative max_width",
                Box::new(|d| d.texts[0].max_width = Some(-1.0)),
            ),
            (
                "NaN max_width",
                Box::new(|d| d.texts[0].max_width = Some(f32::NAN)),
            ),
            (
                "NaN hit box",
                Box::new(|d| d.hit_boxes[0].rect[0] = f32::NAN),
            ),
            (
                "negative hit box w",
                Box::new(|d| d.hit_boxes[0].rect[2] = -3.0),
            ),
            (
                "negative hit box h",
                Box::new(|d| d.hit_boxes[0].rect[3] = -3.0),
            ),
            (
                "tiny font_px below floor",
                Box::new(|d| d.texts[0].font_px = 1e-6),
            ),
            (
                "huge font_px above ceiling",
                Box::new(|d| d.texts[0].font_px = 1000.0),
            ),
            (
                "single text run exceeds byte cap",
                Box::new(|d| d.texts[0].text = "x".repeat(MAX_PLUGIN_TEXT_RUN_BYTES + 1)),
            ),
            (
                "total text bytes exceed cap",
                Box::new(|d| {
                    let base = d.texts[0].clone();
                    d.texts = (0..17)
                        .map(|_| UiText {
                            text: "a".repeat(MAX_PLUGIN_TEXT_RUN_BYTES),
                            ..base.clone()
                        })
                        .collect();
                }),
            ),
            (
                "extreme rect coord f32::MAX",
                Box::new(|d| d.rects[0].rect[0] = f32::MAX),
            ),
            (
                "extreme text z",
                Box::new(|d| d.texts[0].z = MAX_PLUGIN_Z_ABS + 1.0),
            ),
            (
                "out-of-range fill color > 1",
                Box::new(|d| d.rects[0].fill[0] = 1.5),
            ),
            (
                "negative text color",
                Box::new(|d| d.texts[0].color[2] = -0.1),
            ),
            (
                "invalid corner mask",
                Box::new(|d| d.rects[0].corners = 0b1_0000),
            ),
            (
                "oversize hit box id",
                Box::new(|d| d.hit_boxes[0].id = "h".repeat(MAX_PLUGIN_HIT_ID_BYTES + 1)),
            ),
        ];
        for (why, break_it) in cases {
            let mut dl = valid();
            break_it(&mut dl);
            assert!(validate_draw_list(&dl).is_err(), "accepted: {why}");
        }
    }

    #[test]
    fn validate_surface_frame_enforces_combined_caps_fx_passes_and_hit_ids() {
        use crate::draw::{CustomPassOrder, ScrollViewportMeta, ShaderId, UiClipRegion};
        use crate::surface::WakeRequest;
        use crate::text_measure::TextStyle;

        let make_pass = |id: u32| UiCustomPass {
            shader_id: ShaderId(id),
            rect: [0.0, 0.0, 40.0, 40.0],
            z: 0.2,
            order: CustomPassOrder::AfterText,
            params: [[0.5; 4]; 4],
            fallback_rects: vec![rect(); MAX_CUSTOM_PASS_FALLBACK_RECTS],
        };

        // 1. Valid frame at exact caps: 8 distinct UiTextFx tuples + 8 UiCustomPasses + valid
        //    scroll_meta + style + overlay passes cleanly.
        let mut main = valid();
        for i in 0..5 {
            let mut t = text();
            t.style = Some(TextStyle::proportional_sans(14.0));
            t.ellipsize = true;
            t.fx = Some(UiTextFx {
                dilate_px: Some(i as f32 * 0.1),
                softness: Some(1.2),
                gamma: Some(1.0),
                offset_px: Some([0.5, -0.5]),
            });
            main.texts.push(t);
        }
        // Offset-only fx does NOT consume a FieldParams tuple slot.
        for _ in 0..4 {
            let mut t = text();
            t.fx = Some(UiTextFx {
                offset_px: Some([1.0, 2.0]),
                ..UiTextFx::default()
            });
            main.texts.push(t);
        }
        main.custom_passes = (1..=4).map(make_pass).collect();
        main.clips.push(UiClipRegion {
            rect: [0.0, 0.0, 100.0, 100.0],
            rects: Vec::new(),
            texts: Vec::new(),
            scroll_meta: Some(ScrollViewportMeta {
                scroll_id: 1,
                committed_offset: [0.0, 20.0],
                content_size: [100.0, 500.0],
                prebuffer_px: [0.0, 80.0],
                axes: 2,
            }),
            custom_passes: Vec::new(),
        });

        let mut overlay = valid();
        for i in 5..8 {
            let mut t = text();
            t.fx = Some(UiTextFx {
                dilate_px: Some(i as f32 * 0.1),
                softness: Some(1.2),
                gamma: Some(1.0),
                offset_px: None,
            });
            overlay.texts.push(t);
        }
        // Duplicate existing tuple in overlay is allowed (still 8 distinct tuples total).
        let mut dup = text();
        dup.fx = Some(UiTextFx {
            dilate_px: Some(0.0),
            softness: Some(1.2),
            gamma: Some(1.0),
            offset_px: None,
        });
        overlay.texts.push(dup);
        overlay.custom_passes = (5..=8).map(make_pass).collect();

        let base_frame = SurfaceFrame {
            main,
            overlay: Some(overlay),
            clear_color: Some([0.05, 0.06, 0.09, 1.0]),
            wake: WakeRequest::Idle,
        };
        validate_surface_frame(&base_frame).expect("frame at exact caps must pass");

        // 2. 9th distinct UiTextFx tuple across main + overlay is rejected.
        let mut bad_fx = base_frame.clone();
        let mut extra = text();
        extra.fx = Some(UiTextFx {
            dilate_px: Some(1.25),
            ..UiTextFx::default()
        });
        bad_fx.overlay.as_mut().unwrap().texts.push(extra);
        assert!(validate_surface_frame(&bad_fx).is_err());

        // 3. 9th UiCustomPass across main + overlay is rejected.
        let mut bad_pass_cnt = base_frame.clone();
        bad_pass_cnt
            .overlay
            .as_mut()
            .unwrap()
            .custom_passes
            .push(make_pass(9));
        assert!(validate_surface_frame(&bad_pass_cnt).is_err());

        // 4. Combined rect budget across main + overlay enforced.
        let mut combined_rects = SurfaceFrame {
            main: UiDrawList::new(200.0, 200.0),
            overlay: Some(UiDrawList::new(200.0, 200.0)),
            clear_color: None,
            wake: WakeRequest::Idle,
        };
        combined_rects.main.rects = vec![rect(); MAX_PLUGIN_RECTS / 2];
        combined_rects.overlay.as_mut().unwrap().rects = vec![rect(); MAX_PLUGIN_RECTS / 2 + 1];
        assert!(validate_surface_frame(&combined_rects).is_err());

        // 5. Combined hit_box budget across main + overlay enforced.
        let mut combined_hits = SurfaceFrame {
            main: UiDrawList::new(200.0, 200.0),
            overlay: Some(UiDrawList::new(200.0, 200.0)),
            clear_color: None,
            wake: WakeRequest::Idle,
        };
        let hb = UiHitBox {
            id: "ok".into(),
            rect: [0.0, 0.0, 10.0, 10.0],
        };
        combined_hits.main.hit_boxes = vec![hb.clone(); MAX_PLUGIN_HIT_BOXES / 2];
        combined_hits.overlay.as_mut().unwrap().hit_boxes = vec![hb; MAX_PLUGIN_HIT_BOXES / 2 + 1];
        assert!(validate_surface_frame(&combined_hits).is_err());

        // 6. Empty, control, and invisible/bidi format chars in UiHitBox::id rejected.
        for bad_id in [
            "",
            "btn\0x",
            "btn\nnewline",
            "btn\x1besc",
            "btn\t",
            "btn\u{200B}zwsp",
            "btn\u{200F}rlm",
            "btn\u{2028}lsep",
            "btn\u{2029}psep",
            "btn\u{202E}rlo",
            "btn\u{2066}lri",
            "btn\u{FEFF}bom",
        ] {
            let mut f = SurfaceFrame {
                main: valid(),
                ..SurfaceFrame::default()
            };
            f.main.hit_boxes[0].id = bad_id.into();
            assert!(
                validate_surface_frame(&f).is_err(),
                "must reject invalid hit id {bad_id:?}"
            );
        }

        // 7. Invalid custom pass fields, fx bounds, scroll_meta, and clear_color rejected.
        let mut bad_shader_id = base_frame.clone();
        bad_shader_id.main.custom_passes[0].shader_id = ShaderId(0);
        assert!(validate_surface_frame(&bad_shader_id).is_err());

        let mut bad_params = base_frame.clone();
        bad_params.main.custom_passes[0].params[2][1] = f32::NAN;
        assert!(validate_surface_frame(&bad_params).is_err());

        let mut too_many_fb = base_frame.clone();
        too_many_fb.main.custom_passes[0]
            .fallback_rects
            .push(rect());
        assert!(validate_surface_frame(&too_many_fb).is_err());

        let mut bad_dilate = SurfaceFrame {
            main: valid(),
            ..SurfaceFrame::default()
        };
        bad_dilate.main.texts[0].fx = Some(UiTextFx {
            dilate_px: Some(2.0),
            ..UiTextFx::default()
        });
        assert!(validate_surface_frame(&bad_dilate).is_err());

        let mut bad_axes = base_frame.clone();
        bad_axes.main.clips[0].scroll_meta.as_mut().unwrap().axes = 0b100;
        assert!(validate_surface_frame(&bad_axes).is_err());

        let mut bad_clear = base_frame;
        bad_clear.clear_color = Some([0.0, 1.5, 0.0, 1.0]);
        assert!(validate_surface_frame(&bad_clear).is_err());
    }
}
