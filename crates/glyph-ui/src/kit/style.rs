//! Oklab WCAG-AA contrast calibration, semantic accents, and pill/button style bundles.

use crate::draw::clean_color;
use crate::theme::{Color, ThemeTokens};

/// Crisp light ink used atop calibrated solid button fills.
pub const BUTTON_INK_LIGHT: Color = Color::rgba(0.97, 0.98, 1.0, 1.0);

/// Crisp dark ink used atop high-luminance fills when dark ink wins WCAG contrast.
pub const BUTTON_INK_DARK: Color = Color::rgba(0.05, 0.06, 0.09, 1.0);

/// Minimum WCAG 2.1 AA contrast ratio for normal UI text.
pub const WCAG_AA_TEXT_RATIO: f32 = 4.5;

/// Semantic accent palette derived and WCAG-calibrated against the active [`ThemeTokens`].
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct SemanticColors {
    pub success: Color,
    pub warning: Color,
    pub danger: Color,
    pub info: Color,
}

impl SemanticColors {
    /// Derive contrast-safe semantic accents for `theme` (calibrated against both `bg_panel` and
    /// `bg_raised` so text stays `>= 4.5:1` on dark and light themes alike).
    #[must_use]
    pub fn from_theme(theme: &ThemeTokens) -> Self {
        let surfaces = [
            opaque_surface(theme.bg_panel),
            opaque_surface(theme.bg_raised),
        ];
        Self {
            success: ensure_contrast_on_surfaces(
                Color::rgb_hex(0x34d399, 1.0),
                &surfaces,
                WCAG_AA_TEXT_RATIO,
            ),
            warning: ensure_contrast_on_surfaces(
                Color::rgb_hex(0xf59e0b, 1.0),
                &surfaces,
                WCAG_AA_TEXT_RATIO,
            ),
            danger: ensure_contrast_on_surfaces(theme.border_urgent, &surfaces, WCAG_AA_TEXT_RATIO),
            info: ensure_contrast_on_surfaces(theme.accent, &surfaces, WCAG_AA_TEXT_RATIO),
        }
    }
}

/// Visual styling bundle for buttons, chips, tabs, and status badges.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct PillStyle {
    pub fill: Color,
    pub border: Color,
    pub border_width: f32,
    pub text: Color,
}

/// Semantic emphasis tone for [`crate::kit::Canvas::button`].
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum ButtonTone {
    /// High-emphasis primary action with Oklab-calibrated solid fill and crisp light ink.
    Solid(Color),
    /// Neutral raised surface button.
    Subtle,
    /// Soft translucent semantic tint with WCAG-calibrated foreground ink.
    Tinted(Color),
    /// Borderless quiet action button that reveals a subtle fill on hover.
    Ghost,
}

#[inline]
fn opaque_surface(c: Color) -> Color {
    let clean = clean_color(c.0);
    Color([clean[0], clean[1], clean[2], 1.0])
}

/// Composite translucent sRGB foreground `fg` over opaque sRGB `bg`.
#[must_use]
pub fn composite_over(fg: Color, bg: Color) -> Color {
    let f = clean_color(fg.0);
    let b = clean_color(bg.0);
    let a = f[3];
    let inv = 1.0 - a;
    Color([
        (f[0] * a + b[0] * inv).clamp(0.0, 1.0),
        (f[1] * a + b[1] * inv).clamp(0.0, 1.0),
        (f[2] * a + b[2] * inv).clamp(0.0, 1.0),
        1.0,
    ])
}

/// Choose high-contrast ink (`BUTTON_INK_DARK` vs `BUTTON_INK_LIGHT`) over `fill` via WCAG ratio.
#[must_use]
pub fn ink_on(fill: Color) -> Color {
    let bg = opaque_surface(fill);
    if BUTTON_INK_DARK.contrast_ratio(bg) >= BUTTON_INK_LIGHT.contrast_ratio(bg) {
        BUTTON_INK_DARK
    } else {
        BUTTON_INK_LIGHT
    }
}

/// Step `fg` lightness in Oklab (lightening on dark `bg`, darkening on light `bg`) until
/// `fg.contrast_ratio(bg) >= min_ratio`, preserving hue and original alpha.
#[must_use]
pub fn ensure_contrast(fg: Color, bg: Color, min_ratio: f32) -> Color {
    let clean_fg = Color(clean_color(fg.0));
    let opaque_bg = opaque_surface(bg);
    let target = if min_ratio.is_finite() && min_ratio > 1.0 {
        min_ratio.min(20.0)
    } else {
        1.0
    };
    let alpha = clean_fg.0[3];
    let mut candidate = Color([clean_fg.0[0], clean_fg.0[1], clean_fg.0[2], 1.0]);
    if composite_over(candidate.with_alpha(alpha), opaque_bg).contrast_ratio(opaque_bg) >= target {
        return clean_fg;
    }

    let lighten =
        BUTTON_INK_LIGHT.contrast_ratio(opaque_bg) >= BUTTON_INK_DARK.contrast_ratio(opaque_bg);
    let mut lab = candidate.to_oklab();

    for step in 0..18 {
        if lighten {
            lab.l = (lab.l + 0.045).min(0.985);
            if step >= 10 {
                lab.a *= 0.80;
                lab.b *= 0.80;
            }
        } else {
            lab.l = (lab.l - 0.045).max(0.06);
            if step >= 10 {
                lab.a *= 0.80;
                lab.b *= 0.80;
            }
        }
        candidate = Color::from_oklab(lab, 1.0);
        if composite_over(candidate.with_alpha(alpha), opaque_bg).contrast_ratio(opaque_bg)
            >= target
        {
            return candidate.with_alpha(alpha);
        }
    }

    // Fallback to maximum-contrast neutral ink if an extreme mid-tone background cannot be
    // satisfied with remaining chroma (pure black/white guarantees >= sqrt(21) ≈ 4.58:1 on all
    // sRGB backgrounds).
    let best_ink = if lighten {
        if BUTTON_INK_LIGHT.contrast_ratio(opaque_bg) >= target {
            BUTTON_INK_LIGHT
        } else {
            Color::rgba(1.0, 1.0, 1.0, 1.0)
        }
    } else if BUTTON_INK_DARK.contrast_ratio(opaque_bg) >= target {
        BUTTON_INK_DARK
    } else {
        Color::rgba(0.0, 0.0, 0.0, 1.0)
    };
    if composite_over(best_ink.with_alpha(alpha), opaque_bg).contrast_ratio(opaque_bg)
        > composite_over(candidate.with_alpha(alpha), opaque_bg).contrast_ratio(opaque_bg)
    {
        best_ink.with_alpha(alpha)
    } else {
        candidate.with_alpha(alpha)
    }
}

/// Calibrate `fg` so it meets `min_ratio` over every background surface in `surfaces` without
/// ping-ponging when surfaces straddle the mid-luminance crossover.
#[must_use]
pub(crate) fn ensure_contrast_on_surfaces(fg: Color, surfaces: &[Color], min_ratio: f32) -> Color {
    if surfaces.is_empty() {
        return Color(clean_color(fg.0));
    }
    let clean_fg = Color(clean_color(fg.0));
    let alpha = clean_fg.0[3];
    let target = if min_ratio.is_finite() && min_ratio > 1.0 {
        min_ratio.min(20.0)
    } else {
        1.0
    };
    let min_ratio_of = |cand: Color| -> f32 {
        surfaces
            .iter()
            .map(|&s| {
                let bg = opaque_surface(s);
                composite_over(cand.with_alpha(alpha), bg).contrast_ratio(bg)
            })
            .fold(f32::INFINITY, f32::min)
    };

    if min_ratio_of(clean_fg) >= target {
        return clean_fg;
    }

    let search = |lighten: bool| -> (Color, f32) {
        let mut lab = Color([clean_fg.0[0], clean_fg.0[1], clean_fg.0[2], 1.0]).to_oklab();
        let mut best = clean_fg;
        let mut best_ratio = min_ratio_of(clean_fg);
        for step in 0..20 {
            if lighten {
                lab.l = (lab.l + 0.045).min(0.985);
            } else {
                lab.l = (lab.l - 0.045).max(0.06);
            }
            if step >= 10 {
                lab.a *= 0.80;
                lab.b *= 0.80;
            }
            let cand = Color::from_oklab(lab, alpha);
            let r = min_ratio_of(cand);
            if r > best_ratio {
                best = cand;
                best_ratio = r;
            }
            if r >= target {
                return (cand, r);
            }
        }
        let extreme = if lighten {
            Color::rgba(1.0, 1.0, 1.0, alpha)
        } else {
            Color::rgba(0.0, 0.0, 0.0, alpha)
        };
        let er = min_ratio_of(extreme);
        if er > best_ratio {
            (extreme, er)
        } else {
            (best, best_ratio)
        }
    };

    let (light_c, light_r) = search(true);
    let (dark_c, dark_r) = search(false);
    if light_r >= dark_r {
        light_c
    } else {
        dark_c
    }
}

/// Keep a translucent tint color's lightness bounded relative to the theme polarity so extreme
/// accents (e.g. `#ffffff` on dark themes) do not wash out raised surfaces into the mid-tone
/// WCAG dead-zone.
#[must_use]
fn bounded_tint_base(tone: Color, theme: &ThemeTokens) -> Color {
    let clean = opaque_surface(tone);
    let dark_theme = theme.bg_panel.relative_luminance() < 0.25;
    let mut lab = clean.to_oklab();
    if dark_theme && lab.l > 0.68 {
        lab.l = 0.68;
        Color::from_oklab(lab, 1.0)
    } else if !dark_theme && lab.l < 0.32 {
        lab.l = 0.32;
        Color::from_oklab(lab, 1.0)
    } else {
        clean
    }
}

/// Calibrate foreground text color `fg` over a possibly translucent `fill` composited onto the
/// theme's primary card/panel surfaces (`bg_bar`, `bg_panel`, `bg_raised`).
#[must_use]
pub(crate) fn calibrate_over_fill(
    fg: Color,
    fill: Color,
    theme: &ThemeTokens,
    min_ratio: f32,
) -> Color {
    let eff_panel = composite_over(fill, theme.bg_panel);
    let eff_raised = composite_over(fill, theme.bg_raised);
    let eff_bar = composite_over(fill, theme.bg_bar);
    ensure_contrast_on_surfaces(fg, &[eff_panel, eff_raised, eff_bar], min_ratio)
}

/// Deepen bright/pastel/high-chroma accents in Oklab so [`BUTTON_INK_LIGHT`] is guaranteed
/// `>= 4.5:1` WCAG AA across all 12 curated presets and extreme accents.
#[must_use]
pub fn rich_button_fill(base: Color, hovered: bool) -> Color {
    let clean = opaque_surface(base);
    let mut lab = clean.to_oklab();
    let max_l = if hovered { 0.54 } else { 0.49 };
    if lab.l > max_l {
        lab.l = max_l;
    } else if hovered {
        lab.l = (lab.l + 0.05).min(0.55);
    }
    let mut fill = Color::from_oklab(lab, 1.0);
    for step in 0..16 {
        if fill.contrast_ratio(BUTTON_INK_LIGHT) >= WCAG_AA_TEXT_RATIO {
            break;
        }
        lab.l = (lab.l - 0.025).max(0.15);
        if step >= 10 {
            lab.a *= 0.85;
            lab.b *= 0.85;
        }
        fill = Color::from_oklab(lab, 1.0);
    }
    fill
}

/// High-emphasis solid button styling with Oklab-calibrated WCAG-AA fill and crisp light ink.
#[must_use]
pub fn solid_btn_style(base: Color, hovered: bool, disabled: bool, t: &ThemeTokens) -> PillStyle {
    if disabled {
        return subtle_btn_style(t, false, true);
    }
    let fill = rich_button_fill(base, hovered);
    PillStyle {
        fill,
        border: Color(clean_color(base.with_alpha(0.85).0)),
        border_width: 1.0,
        text: BUTTON_INK_LIGHT,
    }
}

/// Neutral raised button styling.
#[must_use]
pub fn subtle_btn_style(t: &ThemeTokens, hovered: bool, disabled: bool) -> PillStyle {
    if disabled {
        PillStyle {
            fill: t.bg_bar.with_alpha(0.65),
            border: t.border_subtle.with_alpha(0.32),
            border_width: 1.0,
            text: t.text_muted.with_alpha(0.50),
        }
    } else if hovered {
        let fill = t.bg_selected;
        PillStyle {
            fill,
            border: t.border_focused.with_alpha(0.65),
            border_width: 1.0,
            text: calibrate_over_fill(t.text_primary, fill, t, WCAG_AA_TEXT_RATIO),
        }
    } else {
        let fill = t.bg_raised;
        PillStyle {
            fill,
            border: t.border_subtle.with_alpha(0.72),
            border_width: 1.0,
            text: calibrate_over_fill(t.text_primary, fill, t, WCAG_AA_TEXT_RATIO),
        }
    }
}

/// Soft-tinted semantic button styling with WCAG-AA contrast calibration over composited fills.
#[must_use]
pub fn tinted_btn_style(tone: Color, hovered: bool, disabled: bool, t: &ThemeTokens) -> PillStyle {
    if disabled {
        return subtle_btn_style(t, false, true);
    }
    let clean = opaque_surface(tone);
    let tint = bounded_tint_base(clean, t);
    let fill = tint.with_alpha(if hovered { 0.22 } else { 0.15 });
    let text = calibrate_over_fill(clean, fill, t, WCAG_AA_TEXT_RATIO);
    PillStyle {
        fill,
        border: clean.with_alpha(if hovered { 0.80 } else { 0.55 }),
        border_width: 1.0,
        text,
    }
}

/// Quiet borderless button styling that reveals a subtle fill on hover.
#[must_use]
pub fn ghost_btn_style(t: &ThemeTokens, hovered: bool, disabled: bool) -> PillStyle {
    if disabled {
        return PillStyle {
            fill: Color::rgba(0.0, 0.0, 0.0, 0.0),
            border: Color::rgba(0.0, 0.0, 0.0, 0.0),
            border_width: 0.0,
            text: t.text_muted.with_alpha(0.50),
        };
    }
    if hovered {
        let fill = t.bg_raised.with_alpha(0.75);
        PillStyle {
            fill,
            border: t.border_subtle.with_alpha(0.55),
            border_width: 1.0,
            text: calibrate_over_fill(t.text_primary, fill, t, WCAG_AA_TEXT_RATIO),
        }
    } else {
        PillStyle {
            fill: Color::rgba(0.0, 0.0, 0.0, 0.0),
            border: Color::rgba(0.0, 0.0, 0.0, 0.0),
            border_width: 0.0,
            text: calibrate_over_fill(
                t.text_primary,
                Color::rgba(0.0, 0.0, 0.0, 0.0),
                t,
                WCAG_AA_TEXT_RATIO,
            ),
        }
    }
}

/// Resolve a [`ButtonTone`] into a contrast-calibrated [`PillStyle`].
#[must_use]
pub fn button_style(tone: ButtonTone, hovered: bool, disabled: bool, t: &ThemeTokens) -> PillStyle {
    match tone {
        ButtonTone::Solid(base) => solid_btn_style(base, hovered, disabled, t),
        ButtonTone::Subtle => subtle_btn_style(t, hovered, disabled),
        ButtonTone::Tinted(col) => tinted_btn_style(col, hovered, disabled, t),
        ButtonTone::Ghost => ghost_btn_style(t, hovered, disabled),
    }
}

/// Standard chip/tab pill styling with WCAG-AA calibrated active text.
#[must_use]
pub fn chip_style(t: &ThemeTokens, active: bool, hovered: bool) -> PillStyle {
    chip_style_tinted(t, t.accent, active, hovered)
}

/// Chip/tab pill styling using an explicit semantic accent `tone`.
#[must_use]
pub fn chip_style_tinted(t: &ThemeTokens, tone: Color, active: bool, hovered: bool) -> PillStyle {
    if active {
        let clean = opaque_surface(tone);
        let tint = bounded_tint_base(clean, t);
        let fill = tint.with_alpha(if hovered { 0.24 } else { 0.18 });
        let text = calibrate_over_fill(clean, fill, t, WCAG_AA_TEXT_RATIO);
        PillStyle {
            fill,
            border: clean.with_alpha(0.76),
            border_width: 1.0,
            text,
        }
    } else if hovered {
        let fill = t.bg_selected.with_alpha(0.82);
        PillStyle {
            fill,
            border: t.border_focused.with_alpha(0.65),
            border_width: 1.0,
            text: calibrate_over_fill(t.text_primary, fill, t, WCAG_AA_TEXT_RATIO),
        }
    } else {
        PillStyle {
            fill: t.bg_raised.with_alpha(0.72),
            border: t.border_subtle.with_alpha(0.58),
            border_width: 1.0,
            text: t.text_muted,
        }
    }
}

/// Non-interactive status badge styling with WCAG-AA calibrated foreground ink.
#[must_use]
pub fn badge_style(tone: Color, t: &ThemeTokens) -> PillStyle {
    let clean = opaque_surface(tone);
    let tint = bounded_tint_base(clean, t);
    let fill = tint.with_alpha(0.16);
    let text = calibrate_over_fill(clean, fill, t, WCAG_AA_TEXT_RATIO);
    PillStyle {
        fill,
        border: clean.with_alpha(0.56),
        border_width: 1.0,
        text,
    }
}

/// Compute clamped pill width for `label` at `font_px` with total horizontal padding `pad_x`.
#[must_use]
pub fn pill_width(
    theme: &ThemeTokens,
    label: &str,
    font_px: f32,
    pad_x: f32,
    min_w: f32,
    max_w: f32,
) -> f32 {
    let raw = theme.text_width(label, font_px).ceil() + pad_x.max(0.0);
    let lo = min_w.max(0.0);
    let hi = max_w.max(lo);
    raw.clamp(lo, hi)
}
