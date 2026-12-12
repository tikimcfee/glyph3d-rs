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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::chrome::{build_status_bar, build_title_bar, MinimapWindow, MinimapWorkspace};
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

    fn status_model() -> StatusBarModel {
        StatusBarModel {
            output_name: "DP-1".into(),
            workspaces: vec![(1, "main".into(), true), (2, "logs".into(), false)],
            focused_title: "wall — glyph".into(),
            projection_label: "ortho".into(),
            overview: true,
            window_count: 3,
            notice: Some(("2 probes".into(), [0.98, 0.72, 0.28, 1.0])),
        }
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
        }
    }

    #[test]
    fn all_six_inputs_round_trip_through_json() {
        let theme = ThemeTokens::warm();
        round_trip(&StatusBarInput {
            model: status_model(),
            width: 1920.0,
            theme: theme.clone(),
        });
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
                    windows: vec![MinimapWindow {
                        window_id: 3,
                        rect: [0.0, 0.0, 800.0, 600.0],
                        focused: true,
                        urgent: true,
                    }],
                }],
            },
            size: (240.0, 80.0),
            theme: theme.clone(),
        });
        round_trip(&PaletteInput {
            model: PaletteModel {
                query: "spl".into(),
                items: vec![("split right".into(), "⌘D".into())],
                selected: 0,
            },
            size: (600.0, 400.0),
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
            theme: theme.clone(),
        });
        round_trip(&WindowFrameInput {
            width: 800.0,
            height: 600.0,
            focused: true,
            urgent: true,
            theme,
        });
    }

    #[test]
    fn input_field_names_are_the_wire_contract() {
        let v = serde_json::to_value(WindowFrameInput {
            width: 1.0,
            height: 2.0,
            focused: false,
            urgent: true,
            theme: ThemeTokens::dark(),
        })
        .unwrap();
        for key in ["width", "height", "focused", "urgent", "theme"] {
            assert!(v.get(key).is_some(), "missing {key}");
        }
        let v = serde_json::to_value(PerfHudInput {
            model: PerfHudModel::default(),
            output_size: (3.0, 4.0),
            theme: ThemeTokens::dark(),
        })
        .unwrap();
        assert_eq!(v["output_size"], serde_json::json!([3.0, 4.0]));
        assert!(serde_json::from_str::<StatusBarInput>(r#"{"width": 1.0}"#).is_err());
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
        let sb = build_status_bar(&status_model(), 1920.0, &theme);
        assert!(!sb.rects.is_empty() && !sb.texts.is_empty());
        validate_draw_list(&sb).unwrap();
        let tb = build_title_bar(&title_model(), 640.0, &theme);
        assert!(!tb.hit_boxes.is_empty());
        validate_draw_list(&tb).unwrap();

        let mut dl = valid();
        dl.rects = vec![rect(); MAX_PLUGIN_RECTS];
        dl.texts = vec![text(); MAX_PLUGIN_TEXTS];
        dl.hit_boxes = vec![dl.hit_boxes[0].clone(); MAX_PLUGIN_HIT_BOXES];
        validate_draw_list(&dl).expect("counts at the caps are accepted");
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
        ];
        for (why, break_it) in cases {
            let mut dl = valid();
            break_it(&mut dl);
            assert!(validate_draw_list(&dl).is_err(), "accepted: {why}");
        }
    }
}
