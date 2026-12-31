//! Widget #12 — `SettingsModal`: compact overlay modal for standalone and embedded `GlyphApp`s.
//!
//! Supports Desktop-follow theme modes (`FollowDesktop`, `FollowWithPatch`, `Preset`), all 12
//! built-in [`THEME_PRESETS`] swatches, optional unfocused-pause toggle, app-specific extra rows,
//! and a 2-column keyboard shortcuts cheatsheet. Distinct from Stage's [`crate::settings::build_settings`].

use crate::draw::{text_y_centered, UiDrawList};
use crate::kit::canvas::Canvas;
use crate::kit::frame::FrameCtx;
use crate::kit::layout_helpers::RowCursor;
use crate::kit::style::{
    chip_style, ensure_contrast, pill_width, solid_btn_style, subtle_btn_style, PillStyle,
    SemanticColors, WCAG_AA_TEXT_RATIO,
};
use crate::kit::z;
use crate::surface::GrantedCapabilities;
use crate::theme::{ThemePreference, ThemeTokens, THEME_PRESETS};

/// Optional app-specific row displayed inside the Settings modal's Behavior section.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SettingsExtraRow {
    pub label: String,
    pub value: String,
    pub choices: Vec<SettingsChoice>,
    pub action_label: Option<String>,
    pub action_hit_id: Option<String>,
}

/// One segmented choice pill inside a [`SettingsExtraRow`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SettingsChoice {
    pub label: String,
    pub hit_id: String,
    pub active: bool,
}

/// Keyboard shortcut entry for the Settings cheatsheet.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ShortcutEntry {
    pub key: &'static str,
    pub desc: &'static str,
}

/// Borrowed data required to build the shared [`build_settings_modal`] overlay.
#[derive(Clone, Copy, Debug)]
pub struct SettingsModalView<'a> {
    pub app_title: &'a str,
    pub active_theme_name: &'a str,
    pub desktop_theme_name: &'a str,
    pub theme_pref: &'a ThemePreference,
    pub has_app_patch: bool,
    pub pause_when_unfocused: Option<bool>,
    pub pause_label: &'a str,
    pub hovered_hit: Option<&'a str>,
    pub caps: GrantedCapabilities,
    pub extra_rows: &'a [SettingsExtraRow],
    pub shortcuts: &'a [ShortcutEntry],
}

impl<'a> SettingsModalView<'a> {
    /// Construct a [`SettingsModalView`] directly from the host's [`FrameCtx`].
    #[must_use]
    pub fn from_ctx(
        app_title: &'a str,
        ctx: &'a FrameCtx<'a>,
        extra_rows: &'a [SettingsExtraRow],
        shortcuts: &'a [ShortcutEntry],
    ) -> Self {
        Self {
            app_title,
            active_theme_name: ctx.active_theme_name,
            desktop_theme_name: ctx.desktop_theme_name,
            theme_pref: ctx.theme_pref,
            has_app_patch: ctx.has_app_patch,
            pause_when_unfocused: ctx.pause_when_unfocused,
            pause_label: "Pause background polling when unfocused",
            hovered_hit: ctx.hovered,
            caps: ctx.caps,
            extra_rows,
            shortcuts,
        }
    }

    /// Customize the label next to the unfocused-pause toggle pill.
    #[must_use]
    pub const fn with_pause_label(mut self, label: &'a str) -> Self {
        self.pause_label = label;
        self
    }
}

/// Parsed interaction from clicking inside [`build_settings_modal`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum SettingsAction {
    Close,
    FollowDesktop,
    FollowDesktopWithAppStyle,
    SelectPreset(String),
    TogglePauseUnfocused,
    ExtraHit(String),
}

/// Parse a hit ID emitted by [`build_settings_modal`].
#[must_use]
pub fn parse_settings_hit(hit_id: &str) -> Option<SettingsAction> {
    match hit_id {
        "settings:close" | "settings:scrim" => return Some(SettingsAction::Close),
        "settings:mode:desktop" => return Some(SettingsAction::FollowDesktop),
        "settings:mode:desktop_patch" => return Some(SettingsAction::FollowDesktopWithAppStyle),
        "settings:toggle_pause" => return Some(SettingsAction::TogglePauseUnfocused),
        _ => {}
    }
    if let Some(theme) = hit_id.strip_prefix("settings:theme:") {
        if !theme.is_empty() {
            return Some(SettingsAction::SelectPreset(theme.to_owned()));
        }
    }
    if let Some(extra) = hit_id.strip_prefix("settings:extra:") {
        if !extra.is_empty() {
            return Some(SettingsAction::ExtraHit(extra.to_owned()));
        }
    }
    None
}

/// Build the shared Settings overlay [`UiDrawList`] centered over `viewport`.
#[must_use]
pub fn build_settings_modal(
    view: &SettingsModalView<'_>,
    theme: &ThemeTokens,
    viewport: (f32, f32),
) -> UiDrawList {
    let w = if viewport.0.is_finite() && viewport.0 > 0.0 {
        viewport.0
    } else {
        320.0
    };
    let h = if viewport.1.is_finite() && viewport.1 > 0.0 {
        viewport.1
    } else {
        240.0
    };
    let sem = SemanticColors::from_theme(theme);
    let mut canvas = Canvas::new((w, h), theme)
        .with_hover(view.hovered_hit)
        .with_caps(view.caps);

    let max_card_w = (w - 16.0).max(1.0).min(w);
    let card_w = (w - 48.0)
        .clamp(440.0_f32.min(max_card_w), 660.0_f32.min(max_card_w))
        .min(max_card_w);
    let cols = if card_w >= 540.0 {
        4
    } else if card_w >= 300.0 {
        3
    } else {
        2
    };
    let theme_rows = THEME_PRESETS.len().div_ceil(cols);
    let theme_grid_h = (theme_rows as f32) * 28.0 + (theme_rows.saturating_sub(1) as f32) * 6.0;

    let show_behavior = view.pause_when_unfocused.is_some() || !view.extra_rows.is_empty();
    let behavior_h = if show_behavior {
        20.0 + if view.pause_when_unfocused.is_some() {
            36.0
        } else {
            0.0
        } + (view.extra_rows.len() as f32) * 34.0
            + 10.0
    } else {
        0.0
    };
    let sc_rows = view.shortcuts.len().div_ceil(2);
    let shortcuts_h = if sc_rows > 0 {
        22.0 + (sc_rows as f32) * 20.0 + 8.0
    } else {
        0.0
    };

    // Header (40) + pad (14) + mode strip (48) + grid + gap + behavior + shortcuts + bottom pad
    let desired_h = 40.0 + 16.0 + 50.0 + theme_grid_h + 14.0 + behavior_h + shortcuts_h + 22.0;
    let max_card_h = (h - 28.0).max(1.0).min(h);
    let card_h = desired_h.min(max_card_h);

    let title = format!("Settings · {}", view.app_title);
    let geom = canvas.modal_shell_with_footer(
        "settings",
        &title,
        (card_w, card_h),
        theme.border_focused,
        0.0,
    );

    let inner_x = geom.body[0];
    let inner_w = geom.body[2];
    let body_bottom = geom.body[1] + geom.body[3];
    let mut y = geom.body[1];

    let small = canvas.small_px;
    let tiny = canvas.tiny_px;

    // Section 1: Theme mode selector + 12-preset swatch grid.
    if y + 18.0 <= body_bottom {
        canvas.text(
            [inner_x, y],
            "THEME",
            theme.text_muted,
            tiny,
            inner_w,
            z::MODAL_CONTENT,
        );
        y += 18.0;
    }

    if y + 28.0 <= body_bottom {
        let mut mode_row = RowCursor::new([inner_x, y, inner_w, 26.0], 0.0);
        let follow_lbl = format!("Follow Desktop ({})", view.desktop_theme_name);
        let follow_w = pill_width(theme, &follow_lbl, tiny, 18.0, 120.0, inner_w * 0.52);
        let is_follow = matches!(view.theme_pref, ThemePreference::FollowDesktop);
        if let Some(r) = mode_row.take_left(follow_w, 24.0, 6.0) {
            let hov = canvas.is_hovered("settings:mode:desktop");
            let _ = canvas.pill(
                r,
                Some("settings:mode:desktop"),
                &follow_lbl,
                tiny,
                chip_style(theme, is_follow, hov),
                z::MODAL_CONTENT,
            );
        }

        if view.has_app_patch {
            let patch_lbl = "Follow + App Style";
            let patch_w = pill_width(theme, patch_lbl, tiny, 18.0, 110.0, inner_w * 0.42);
            let is_patch = matches!(view.theme_pref, ThemePreference::FollowWithPatch { .. });
            if let Some(r) = mode_row.take_left(patch_w, 24.0, 6.0) {
                let hov = canvas.is_hovered("settings:mode:desktop_patch");
                let _ = canvas.pill(
                    r,
                    Some("settings:mode:desktop_patch"),
                    patch_lbl,
                    tiny,
                    chip_style(theme, is_patch, hov),
                    z::MODAL_CONTENT,
                );
            }
        }

        if let ThemePreference::Preset { .. } = view.theme_pref {
            let pinned_lbl = format!("Pinned: {}", view.active_theme_name);
            if let Some(rem) = mode_row.take_remaining(24.0) {
                canvas.text_right(
                    [rem[0], text_y_centered(rem, tiny)],
                    rem[2],
                    &pinned_lbl,
                    theme.text_muted,
                    tiny,
                    z::MODAL_CONTENT,
                );
            }
        }
        y += 32.0;
    }

    let gap = 6.0;
    let cell_w = ((inner_w - gap * ((cols - 1) as f32)) / (cols as f32)).floor();
    let cell_h = 28.0;
    for (idx, preset) in THEME_PRESETS.iter().enumerate() {
        let row = idx / cols;
        let col = idx % cols;
        let rx = inner_x + (col as f32) * (cell_w + gap);
        let ry = y + (row as f32) * (cell_h + gap);
        if ry + cell_h > body_bottom {
            break;
        }
        let hit_id = format!("settings:theme:{}", preset.name);
        let active = preset.name.eq_ignore_ascii_case(view.active_theme_name);
        let hovered = canvas.is_hovered(&hit_id);
        let style = chip_style(theme, active, hovered);
        let rect = [rx, ry, cell_w, cell_h];
        if let Some(r) = canvas.boxed(
            rect,
            style.fill,
            style.border,
            style.border_width,
            theme.radius_sm,
            z::MODAL_CONTENT,
        ) {
            let preview_tok = (preset.build_tokens)();
            let dot_y = r[1] + (r[3] - 8.0) * 0.5;
            let _ = canvas.flat(
                [r[0] + 8.0, dot_y, 8.0, 8.0],
                preview_tok.accent,
                4.0,
                z::MODAL_CONTENT + 0.04,
            );
            let label_x = r[0] + 21.0;
            let label_w = (r[0] + r[2] - label_x - 6.0).max(8.0);
            canvas.text(
                [label_x, text_y_centered(r, tiny)],
                preset.name,
                style.text,
                tiny,
                label_w,
                z::MODAL_CONTENT + 0.04,
            );
            canvas.hit(&hit_id, r);
        }
    }
    y += theme_grid_h + 14.0;

    // Section 2: Behavior & App-Specific Rows.
    if show_behavior && y + 20.0 <= body_bottom {
        canvas.text(
            [inner_x, y],
            "BEHAVIOR",
            theme.text_muted,
            tiny,
            inner_w,
            z::MODAL_CONTENT,
        );
        y += 20.0;
    }

    if let Some(paused) = view.pause_when_unfocused {
        if y + 30.0 <= body_bottom {
            let row_rect = [inner_x, y, inner_w, 30.0];
            let _ = canvas.boxed(
                row_rect,
                theme.bg_raised.with_alpha(0.65),
                theme.border_subtle.with_alpha(0.45),
                1.0,
                theme.radius_sm,
                z::MODAL_CONTENT - 0.02,
            );
            let mut row = RowCursor::new(row_rect, 8.0);
            if let Some(btn_rect) = row.take_right(56.0, 24.0, 8.0) {
                let hov = canvas.is_hovered("settings:toggle_pause");
                let btn_style = if paused {
                    solid_btn_style(sem.success, hov, false, theme)
                } else {
                    subtle_btn_style(theme, hov, false)
                };
                let _ = canvas.pill_radius(
                    btn_rect,
                    Some("settings:toggle_pause"),
                    if paused { "ON" } else { "OFF" },
                    tiny,
                    btn_style,
                    12.0,
                    z::MODAL_CONTENT,
                );
            }
            if let Some(lbl_rect) = row.take_remaining(30.0) {
                canvas.text(
                    [lbl_rect[0], text_y_centered(lbl_rect, small)],
                    view.pause_label,
                    theme.text_primary,
                    small,
                    lbl_rect[2],
                    z::MODAL_CONTENT + 0.02,
                );
            }
            y += 36.0;
        }
    }

    for extra in view.extra_rows {
        if y + 30.0 > body_bottom {
            break;
        }
        let row_rect = [inner_x, y, inner_w, 30.0];
        let _ = canvas.boxed(
            row_rect,
            theme.bg_raised.with_alpha(0.65),
            theme.border_subtle.with_alpha(0.45),
            1.0,
            theme.radius_sm,
            z::MODAL_CONTENT - 0.02,
        );
        let mut row = RowCursor::new(row_rect, 8.0);

        if let (Some(lbl), Some(hit_id)) = (&extra.action_label, &extra.action_hit_id) {
            let full_hit = format!("settings:extra:{hit_id}");
            let bw = pill_width(theme, lbl, tiny, 18.0, 56.0, 120.0);
            if let Some(ar) = row.take_right(bw, 24.0, 6.0) {
                let hov = canvas.is_hovered(&full_hit);
                let _ = canvas.pill(
                    ar,
                    Some(&full_hit),
                    lbl,
                    tiny,
                    subtle_btn_style(theme, hov, false),
                    z::MODAL_CONTENT,
                );
            }
        }

        for ch in extra.choices.iter().rev() {
            let full_hit = format!("settings:extra:{}", ch.hit_id);
            let bw = pill_width(theme, &ch.label, tiny, 16.0, 40.0, 90.0);
            if row.remaining_width() < bw + 100.0 {
                break;
            }
            if let Some(cr) = row.take_right(bw, 24.0, 4.0) {
                let hov = canvas.is_hovered(&full_hit);
                let _ = canvas.pill(
                    cr,
                    Some(&full_hit),
                    &ch.label,
                    tiny,
                    chip_style(theme, ch.active, hov),
                    z::MODAL_CONTENT,
                );
            }
        }

        let lbl_w = theme
            .text_width(&extra.label, small)
            .ceil()
            .clamp(20.0, 160.0)
            .min(row.remaining_width());
        if let Some(lr) = row.take_left(lbl_w, 30.0, 8.0) {
            canvas.text(
                [lr[0], text_y_centered(lr, small)],
                &extra.label,
                theme.text_primary,
                small,
                lr[2],
                z::MODAL_CONTENT + 0.02,
            );
        }
        if !extra.value.is_empty() {
            if let Some(vr) = row.take_remaining(30.0) {
                if vr[2] > 20.0 {
                    canvas.text(
                        [vr[0], text_y_centered(vr, tiny)],
                        &extra.value,
                        theme.text_muted,
                        tiny,
                        vr[2],
                        z::MODAL_CONTENT + 0.02,
                    );
                }
            }
        }
        y += 34.0;
    }

    // Section 3: Keyboard shortcuts cheatsheet (2 columns).
    if !view.shortcuts.is_empty() && y + 36.0 <= body_bottom {
        y += 6.0;
        canvas.text(
            [inner_x, y],
            "KEYBOARD SHORTCUTS",
            theme.text_muted,
            tiny,
            inner_w,
            z::MODAL_CONTENT,
        );
        y += 18.0;

        let half_w = ((inner_w - 14.0) * 0.5).floor();
        let keycap_ink = ensure_contrast(theme.accent, theme.bg_bar, WCAG_AA_TEXT_RATIO);
        for (i, sc) in view.shortcuts.iter().enumerate() {
            let row = i / 2;
            let col = i % 2;
            let sx = inner_x + (col as f32) * (half_w + 14.0);
            let sy = y + (row as f32) * 20.0;
            if sy + 18.0 > body_bottom {
                break;
            }
            let key_w = pill_width(theme, sc.key, tiny, 12.0, 32.0, 86.0).min(half_w * 0.45);
            let _ = canvas.pill(
                [sx, sy, key_w, 17.0],
                None,
                sc.key,
                tiny,
                PillStyle {
                    fill: theme.bg_bar.with_alpha(1.0),
                    border: theme.border_subtle.with_alpha(0.55),
                    border_width: 1.0,
                    text: keycap_ink,
                },
                z::MODAL_CONTENT,
            );
            let dx = sx + key_w + 8.0;
            let dw = (sx + half_w - dx).max(10.0);
            canvas.text(
                [dx, text_y_centered([dx, sy, dw, 17.0], tiny)],
                sc.desc,
                theme.text_muted,
                tiny,
                dw,
                z::MODAL_CONTENT,
            );
        }
    }

    canvas.finish()
}
