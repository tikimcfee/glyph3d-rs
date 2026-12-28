//! Canonical serialized request envelopes and output validation for hot-reloaded `glyph-ui`
//! chrome plugins, shared by the `glyph-ui-live` `cdylib` and `glyph-host`.

use serde::{Deserialize, Serialize};

use crate::chrome::{MinimapModel, PerfHudModel, TitleBarModel};
use crate::draw::{UiDrawList, UiRect, UiShadow, UiText};
use crate::palette::PaletteModel;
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

fn validate_text(t: &UiText, label: &str, total_text_bytes: &mut usize) -> Result<(), String> {
    if t.text.len() > MAX_PLUGIN_TEXT_RUN_BYTES {
        return Err(format!(
            "{label} byte length {} exceeds cap {}",
            t.text.len(),
            MAX_PLUGIN_TEXT_RUN_BYTES
        ));
    }
    *total_text_bytes = total_text_bytes.saturating_add(t.text.len());
    if *total_text_bytes > MAX_PLUGIN_TOTAL_TEXT_BYTES {
        return Err(format!(
            "UiDrawList total text bytes {total_text_bytes} exceeds cap {MAX_PLUGIN_TOTAL_TEXT_BYTES}"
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
    Ok(())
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
    if dl.clips.len() > MAX_PLUGIN_CLIPS {
        return Err(format!(
            "UiDrawList clip count {} exceeds cap {}",
            dl.clips.len(),
            MAX_PLUGIN_CLIPS
        ));
    }
    let total_rects = dl
        .rects
        .len()
        .saturating_add(dl.shadows.len())
        .saturating_add(dl.clips.iter().map(|c| c.rects.len()).sum());
    if total_rects > MAX_PLUGIN_RECTS {
        return Err(format!(
            "UiDrawList rect count {total_rects} exceeds cap {MAX_PLUGIN_RECTS}"
        ));
    }
    let total_texts = dl
        .texts
        .len()
        .saturating_add(dl.clips.iter().map(|c| c.texts.len()).sum());
    if total_texts > MAX_PLUGIN_TEXTS {
        return Err(format!(
            "UiDrawList text count {total_texts} exceeds cap {MAX_PLUGIN_TEXTS}"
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
        validate_rect(r, &format!("rect[{idx}]"))?;
    }
    for (idx, s) in dl.shadows.iter().enumerate() {
        validate_shadow(s, &format!("shadow[{idx}]"))?;
    }
    let mut total_text_bytes: usize = 0;
    for (idx, t) in dl.texts.iter().enumerate() {
        validate_text(t, &format!("text[{idx}]"), &mut total_text_bytes)?;
    }
    for (ci, clip) in dl.clips.iter().enumerate() {
        if clip
            .rect
            .iter()
            .any(|v| !v.is_finite() || v.abs() > MAX_PLUGIN_COORD_PX)
            || clip.rect[2] < 0.0
            || clip.rect[3] < 0.0
        {
            return Err(format!("clip[{ci}] has invalid geometry {:?}", clip.rect));
        }
        for (ri, r) in clip.rects.iter().enumerate() {
            validate_rect(r, &format!("clip[{ci}].rect[{ri}]"))?;
        }
        for (ti, t) in clip.texts.iter().enumerate() {
            validate_text(t, &format!("clip[{ci}].text[{ti}]"), &mut total_text_bytes)?;
        }
    }
    for (idx, h) in dl.hit_boxes.iter().enumerate() {
        if h.id.len() > MAX_PLUGIN_HIT_ID_BYTES {
            return Err(format!(
                "hit_box[{idx}] id length {} exceeds cap {}",
                h.id.len(),
                MAX_PLUGIN_HIT_ID_BYTES
            ));
        }
        if h.rect
            .iter()
            .any(|v| !v.is_finite() || v.abs() > MAX_PLUGIN_COORD_PX)
            || h.rect[2] < 0.0
            || h.rect[3] < 0.0
        {
            return Err(format!("hit_box[{idx}] has invalid geometry {:?}", h.rect));
        }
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
        UiText {
            pos: [4.0, 5.0],
            text: "hi".into(),
            color: [1.0; 4],
            font_px: 13.0,
            max_width: Some(100.0),
            z: 1.0,
        }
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
}
