//! Deep-merge theme tokens for native `glyph-ui` surfaces (zero `egui`).

use std::borrow::Cow;

use serde::{Deserialize, Deserializer, Serialize};

use crate::color_space::{
    convert_space, ColorSpace, LinearRgb, Oklab, Oklch, PerceptualAdjust, Transfer,
};

/// sRGB 0..1 RGBA color for GPU shaders.
///
/// Deserializes from either `[r, g, b, a]` floats or a `#rrggbb` / `#rrggbbaa` hex string.
#[derive(Clone, Copy, Debug, PartialEq, Serialize)]
pub struct Color(pub [f32; 4]);

impl<'de> Deserialize<'de> for Color {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        #[derive(Deserialize)]
        #[serde(untagged)]
        enum ColorRepr {
            Array([f32; 4]),
            Hex(String),
        }
        match ColorRepr::deserialize(deserializer)? {
            ColorRepr::Array(rgba) => Ok(Self(rgba)),
            ColorRepr::Hex(s) => Self::parse_hex(&s).map_err(serde::de::Error::custom),
        }
    }
}

impl Color {
    #[must_use]
    pub const fn rgba(r: f32, g: f32, b: f32, a: f32) -> Self {
        Self([r, g, b, a])
    }

    #[must_use]
    pub fn from_u8(rgba: [u8; 4]) -> Self {
        Self([
            f32::from(rgba[0]) / 255.0,
            f32::from(rgba[1]) / 255.0,
            f32::from(rgba[2]) / 255.0,
            f32::from(rgba[3]) / 255.0,
        ])
    }

    /// Parse `#rrggbb` or `#rrggbbaa` into sRGB `0..=1` RGBA floats.
    pub fn parse_hex(text: &str) -> Result<Self, String> {
        let hex = text
            .strip_prefix('#')
            .ok_or_else(|| format!("colour '{text}' must start with #"))?;
        if !(hex.len() == 6 || hex.len() == 8) || !hex.bytes().all(|b| b.is_ascii_hexdigit()) {
            return Err(format!("colour '{text}' must be #rrggbb or #rrggbbaa"));
        }
        let byte = |i: usize| u8::from_str_radix(&hex[i..i + 2], 16).unwrap_or(0);
        let a = if hex.len() == 8 { byte(6) } else { 0xff };
        Ok(Self::from_u8([byte(0), byte(2), byte(4), a]))
    }

    #[must_use]
    pub fn to_hex(self) -> String {
        let to_u8 = |v: f32| -> u8 {
            if v.is_finite() {
                (v.clamp(0.0, 1.0) * 255.0).round() as u8
            } else {
                0
            }
        };
        let [r, g, b, a] = [
            to_u8(self.0[0]),
            to_u8(self.0[1]),
            to_u8(self.0[2]),
            to_u8(self.0[3]),
        ];
        if a == 0xff {
            format!("#{r:02x}{g:02x}{b:02x}")
        } else {
            format!("#{r:02x}{g:02x}{b:02x}{a:02x}")
        }
    }

    #[must_use]
    pub const fn with_alpha(self, a: f32) -> Self {
        Self([self.0[0], self.0[1], self.0[2], a])
    }

    #[must_use]
    pub const fn rgb_hex(rgb: u32, a: f32) -> Self {
        Self::rgba(
            ((rgb >> 16) & 0xff) as f32 / 255.0,
            ((rgb >> 8) & 0xff) as f32 / 255.0,
            (rgb & 0xff) as f32 / 255.0,
            a,
        )
    }

    /// Construct an sRGB [`Color`] from HSV (`h_deg` in degrees, `s` and `v` in `0..=1`) and alpha.
    #[must_use]
    pub fn from_hsv(h_deg: f32, s: f32, v: f32, a: f32) -> Self {
        let h_deg = if h_deg.is_finite() { h_deg } else { 0.0 };
        let h = h_deg.rem_euclid(360.0) / 60.0;
        let s = if s.is_finite() {
            s.clamp(0.0, 1.0)
        } else {
            0.0
        };
        let v = if v.is_finite() {
            v.clamp(0.0, 1.0)
        } else {
            0.0
        };
        let a = if a.is_finite() {
            a.clamp(0.0, 1.0)
        } else {
            1.0
        };
        let c = v * s;
        let x = c * (1.0 - ((h % 2.0) - 1.0).abs());
        let m = v - c;
        let (r, g, b) = match h as u32 {
            0 => (c, x, 0.0),
            1 => (x, c, 0.0),
            2 => (0.0, c, x),
            3 => (0.0, x, c),
            4 => (x, 0.0, c),
            _ => (c, 0.0, x),
        };
        Self([r + m, g + m, b + m, a])
    }

    /// Convert this color's RGB channels to `[hue_deg (0..360), saturation (0..=1), value (0..=1)]`.
    #[must_use]
    pub fn to_hsv(self) -> [f32; 3] {
        let unit = |v: f32| {
            if v.is_finite() {
                v.clamp(0.0, 1.0)
            } else {
                0.0
            }
        };
        let (r, g, b) = (unit(self.0[0]), unit(self.0[1]), unit(self.0[2]));
        let max = r.max(g).max(b);
        let min = r.min(g).min(b);
        let d = max - min;
        let h = if d <= 1e-6 {
            0.0
        } else if (max - r).abs() <= 1e-6 {
            60.0 * (((g - b) / d).rem_euclid(6.0))
        } else if (max - g).abs() <= 1e-6 {
            60.0 * ((b - r) / d + 2.0)
        } else {
            60.0 * ((r - g) / d + 4.0)
        };
        let s = if max <= 1e-6 { 0.0 } else { d / max };
        [h, s, max]
    }

    /// Decode this sRGB [`Color`] into linear-light RGB (`Transfer::Srgb`).
    #[inline]
    #[must_use]
    pub fn to_linear_rgb(self) -> LinearRgb {
        Transfer::Srgb.decode_rgb(LinearRgb::new(self.0[0], self.0[1], self.0[2]))
    }

    /// Encode linear-light sRGB back into a clamped sRGB [`Color`] with alpha `a`.
    #[inline]
    #[must_use]
    pub fn from_linear_rgb(rgb: LinearRgb, a: f32) -> Self {
        let enc = Transfer::Srgb.encode_rgb(rgb.clean());
        let clamp = |v: f32| {
            if v.is_finite() {
                v.clamp(0.0, 1.0)
            } else {
                0.0
            }
        };
        let alpha = if a.is_finite() {
            a.clamp(0.0, 1.0)
        } else {
            1.0
        };
        Self([clamp(enc.r), clamp(enc.g), clamp(enc.b), alpha])
    }

    /// Convert this sRGB [`Color`] to Ottosson's perceptually uniform [`Oklab`].
    #[inline]
    #[must_use]
    pub fn to_oklab(self) -> Oklab {
        Oklab::from_linear_srgb(self.to_linear_rgb())
    }

    /// Convert [`Oklab`] back into a clamped sRGB [`Color`] with alpha `a`.
    #[inline]
    #[must_use]
    pub fn from_oklab(lab: Oklab, a: f32) -> Self {
        Self::from_linear_rgb(lab.to_linear_srgb(), a)
    }

    /// Convert this sRGB [`Color`] to polar [`Oklch`].
    #[inline]
    #[must_use]
    pub fn to_oklch(self) -> Oklch {
        self.to_oklab().to_oklch()
    }

    /// Convert polar [`Oklch`] back into a clamped sRGB [`Color`] with alpha `a`.
    #[inline]
    #[must_use]
    pub fn from_oklch(lch: Oklch, a: f32) -> Self {
        Self::from_oklab(lch.to_oklab(), a)
    }

    /// Perceptually uniform interpolation between `self` and `other` in OKLab space
    /// (`t` clamped to `0..=1`; alpha interpolated linearly).
    #[inline]
    #[must_use]
    pub fn mix_oklab(self, other: Self, t: f32) -> Self {
        let t = if t.is_finite() {
            t.clamp(0.0, 1.0)
        } else {
            0.0
        };
        let lab = self.to_oklab().lerp(other.to_oklab(), t);
        let a0 = if self.0[3].is_finite() {
            self.0[3].clamp(0.0, 1.0)
        } else {
            1.0
        };
        let a1 = if other.0[3].is_finite() {
            other.0[3].clamp(0.0, 1.0)
        } else {
            1.0
        };
        Self::from_oklab(lab, a0 + (a1 - a0) * t)
    }

    /// Adjust perceptual lightness (`-1..=1`), chroma scale (`0..=4`), and hue shift (degrees)
    /// in a single zero-allocation OKLab round-trip.
    #[inline]
    #[must_use]
    pub fn adjust_oklab(self, delta_l: f32, chroma_scale: f32, hue_shift_deg: f32) -> Self {
        let adjusted = PerceptualAdjust {
            hue_deg: hue_shift_deg,
            saturation: chroma_scale,
            lightness: delta_l,
            vibrance: 0.0,
        }
        .apply(self.to_linear_rgb());
        Self::from_linear_rgb(adjusted, self.0[3])
    }

    /// Convert this sRGB [`Color`] to linear Display P3 without gamut clipping.
    #[inline]
    #[must_use]
    pub fn to_display_p3_linear(self) -> LinearRgb {
        convert_space(
            self.to_linear_rgb(),
            ColorSpace::LinearSrgb,
            ColorSpace::LinearDisplayP3,
        )
    }

    /// Convert linear Display P3 back to a clamped sRGB [`Color`] with alpha `a`.
    #[inline]
    #[must_use]
    pub fn from_display_p3_linear(rgb: LinearRgb, a: f32) -> Self {
        Self::from_linear_rgb(
            convert_space(rgb, ColorSpace::LinearDisplayP3, ColorSpace::LinearSrgb),
            a,
        )
    }

    /// CIE relative luminance `Y` (`0.0` black .. `1.0` white) in linear sRGB.
    #[inline]
    #[must_use]
    pub fn relative_luminance(self) -> f32 {
        self.to_linear_rgb()
            .relative_luminance_srgb()
            .clamp(0.0, 1.0)
    }

    /// WCAG 2.1 contrast ratio (`1.0..=21.0`) between `self` and `other`.
    #[inline]
    #[must_use]
    pub fn contrast_ratio(self, other: Self) -> f32 {
        let l1 = self.relative_luminance();
        let l2 = other.relative_luminance();
        let (hi, lo) = if l1 >= l2 { (l1, l2) } else { (l2, l1) };
        (hi + 0.05) / (lo + 0.05)
    }
}

/// Advance of one column of Monaspace Neon in em (`advance / font_px`): the family Stage draws
/// its chrome with unless `compose.font_family` says otherwise.
pub const DEFAULT_UI_CHAR_ASPECT: f32 = 0.541_484_7;

fn default_char_aspect() -> f32 {
    DEFAULT_UI_CHAR_ASPECT
}

/// Default focused pane outer border width in logical pixels.
pub const DEFAULT_FOCUS_BORDER_WIDTH: f32 = 1.5;
/// Default focused pane outer halo width in logical pixels (`0.0` disables the glow).
pub const DEFAULT_FOCUS_GLOW_WIDTH: f32 = 2.75;
/// Default focused pane outer halo alpha multiplier in `0.0..=1.0`.
pub const DEFAULT_FOCUS_GLOW_ALPHA: f32 = 0.22;

fn default_focus_border_width() -> f32 {
    DEFAULT_FOCUS_BORDER_WIDTH
}

fn default_focus_glow_width() -> f32 {
    DEFAULT_FOCUS_GLOW_WIDTH
}

fn default_focus_glow_alpha() -> f32 {
    DEFAULT_FOCUS_GLOW_ALPHA
}

/// Complete theme token set used by all native `glyph-ui` surfaces.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct ThemeTokens {
    pub bg_bar: Color,
    pub bg_panel: Color,
    pub bg_raised: Color,
    pub bg_selected: Color,
    pub bg_scrim: Color,
    pub border_subtle: Color,
    pub border_focused: Color,
    pub border_urgent: Color,
    pub text_primary: Color,
    pub text_muted: Color,
    pub accent: Color,
    pub radius_sm: f32,
    pub radius_md: f32,
    pub spacing: f32,
    pub titlebar_height: f32,
    pub border_width: f32,
    /// Outer border width (logical px) drawn around the focused window pane (`0.0..=8.0`).
    #[serde(default = "default_focus_border_width")]
    pub focus_border_width: f32,
    /// Soft outer halo width (logical px) drawn outside the focused pane border (`0.0..=12.0`).
    #[serde(default = "default_focus_glow_width")]
    pub focus_glow_width: f32,
    /// Opacity multiplier (`0.0..=1.0`) for the focused pane outer halo.
    #[serde(default = "default_focus_glow_alpha")]
    pub focus_glow_alpha: f32,
    pub font_px: f32,
    /// Advance of one column of the font the chrome is drawn with, in em (`advance / font_px`,
    /// `StageFont::aspect`): what every builder estimates a text's width with. A fact of the
    /// renderer's font, not a setting, so it is never serialized: a host stamps it from its
    /// compositor ([`ThemeTokens::with_char_aspect`]), and a theme read from a file or a plugin
    /// request has [`DEFAULT_UI_CHAR_ASPECT`].
    #[serde(skip, default = "default_char_aspect")]
    pub char_aspect: f32,
}

impl Default for ThemeTokens {
    fn default() -> Self {
        Self::dark()
    }
}

impl ThemeTokens {
    /// This theme measuring text with `char_aspect` (kept when it is not a usable number).
    #[must_use]
    pub fn with_char_aspect(mut self, char_aspect: f32) -> Self {
        if char_aspect.is_finite() && char_aspect > 0.1 && char_aspect <= 2.0 {
            self.char_aspect = char_aspect;
        }
        self
    }

    /// [`Self::char_aspect`], or the default family's when it is not a usable number.
    #[inline]
    #[must_use]
    pub fn effective_char_aspect(&self) -> f32 {
        if self.char_aspect.is_finite() && self.char_aspect > 0.1 && self.char_aspect <= 2.0 {
            self.char_aspect
        } else {
            DEFAULT_UI_CHAR_ASPECT
        }
    }

    /// Width of `cols` display columns at `font_px`, as the compositor draws them.
    #[inline]
    #[must_use]
    pub fn cols_width(&self, cols: usize, font_px: f32) -> f32 {
        crate::draw::cols_width(cols, font_px, self.effective_char_aspect())
    }

    /// Width of `text` at `font_px`, measured in Unicode display columns.
    #[inline]
    #[must_use]
    pub fn text_width(&self, text: &str, font_px: f32) -> f32 {
        crate::draw::text_width(text, font_px, self.effective_char_aspect())
    }

    /// `text` as it fits `max_width` at `font_px`: whole, or cut on a grapheme boundary and
    /// ended with an ellipsis. Every builder's fit for text it does not control.
    #[must_use]
    pub fn fit<'a>(&self, text: &'a str, max_width: f32, font_px: f32) -> Cow<'a, str> {
        crate::draw::fit_text(text, max_width, font_px, self.effective_char_aspect())
    }

    /// How many whole display columns fit in `width` at `font_px`.
    #[inline]
    #[must_use]
    pub fn cols_in(&self, width: f32, font_px: f32) -> usize {
        let advance = self.cols_width(1, font_px);
        if advance > 0.0 && width.is_finite() && width > 0.0 {
            // A hair of slack, so a width computed from N columns holds N columns.
            ((width + 0.01) / advance) as usize
        } else {
            0
        }
    }

    /// Curated dark slate default theme.
    #[must_use]
    pub fn dark() -> Self {
        Self {
            bg_bar: Color::rgba(0.075, 0.085, 0.115, 0.95),
            bg_panel: Color::rgba(0.105, 0.118, 0.155, 0.96),
            bg_raised: Color::rgba(0.145, 0.165, 0.215, 0.96),
            bg_selected: Color::rgba(0.18, 0.25, 0.37, 0.92),
            bg_scrim: Color::rgba(0.02, 0.03, 0.05, 0.62),
            border_subtle: Color::rgba(0.28, 0.32, 0.40, 0.36),
            border_focused: Color::rgba(0.42, 0.65, 0.92, 0.88),
            border_urgent: Color::rgba(0.96, 0.44, 0.34, 0.95),
            text_primary: Color::rgba(0.91, 0.93, 0.97, 1.0),
            text_muted: Color::rgba(0.58, 0.63, 0.72, 1.0),
            accent: Color::rgba(0.46, 0.70, 0.95, 1.0),
            radius_sm: 5.0,
            radius_md: 8.0,
            spacing: 8.0,
            titlebar_height: 24.0,
            border_width: 1.0,
            focus_border_width: DEFAULT_FOCUS_BORDER_WIDTH,
            focus_glow_width: DEFAULT_FOCUS_GLOW_WIDTH,
            focus_glow_alpha: DEFAULT_FOCUS_GLOW_ALPHA,
            font_px: 13.0,
            char_aspect: DEFAULT_UI_CHAR_ASPECT,
        }
    }

    /// High-contrast dark preset for sharp legibility and distinct focus/urgent outlines.
    #[must_use]
    pub fn high_contrast() -> Self {
        Self {
            bg_bar: Color::rgba(0.02, 0.02, 0.03, 0.98),
            bg_panel: Color::rgba(0.04, 0.04, 0.06, 0.98),
            bg_raised: Color::rgba(0.10, 0.11, 0.14, 1.0),
            bg_selected: Color::rgba(0.14, 0.30, 0.56, 1.0),
            bg_scrim: Color::rgba(0.0, 0.0, 0.0, 0.78),
            border_subtle: Color::rgba(0.48, 0.52, 0.62, 1.0),
            border_focused: Color::rgba(0.30, 0.85, 1.0, 1.0),
            border_urgent: Color::rgba(1.0, 0.32, 0.22, 1.0),
            text_primary: Color::rgba(1.0, 1.0, 1.0, 1.0),
            text_muted: Color::rgba(0.78, 0.82, 0.88, 1.0),
            accent: Color::rgba(0.35, 0.88, 1.0, 1.0),
            radius_sm: 3.0,
            radius_md: 6.0,
            spacing: 8.0,
            titlebar_height: 26.0,
            border_width: 2.0,
            focus_border_width: 2.5,
            focus_glow_width: 3.5,
            focus_glow_alpha: 0.32,
            font_px: 13.5,
            char_aspect: DEFAULT_UI_CHAR_ASPECT,
        }
    }

    /// Warm charcoal & amber preset.
    #[must_use]
    pub fn warm() -> Self {
        Self {
            bg_bar: Color::rgba(0.10, 0.09, 0.08, 0.95),
            bg_panel: Color::rgba(0.14, 0.12, 0.11, 0.96),
            bg_raised: Color::rgba(0.20, 0.17, 0.15, 0.98),
            bg_selected: Color::rgba(0.38, 0.27, 0.18, 0.98),
            bg_scrim: Color::rgba(0.04, 0.03, 0.02, 0.64),
            border_subtle: Color::rgba(0.35, 0.31, 0.27, 0.42),
            border_focused: Color::rgba(0.92, 0.66, 0.34, 0.90),
            border_urgent: Color::rgba(0.96, 0.38, 0.28, 0.95),
            text_primary: Color::rgba(0.96, 0.93, 0.88, 1.0),
            text_muted: Color::rgba(0.71, 0.66, 0.59, 1.0),
            accent: Color::rgba(0.95, 0.70, 0.38, 1.0),
            radius_sm: 5.0,
            radius_md: 8.0,
            spacing: 8.0,
            titlebar_height: 24.0,
            border_width: 1.0,
            focus_border_width: DEFAULT_FOCUS_BORDER_WIDTH,
            focus_glow_width: DEFAULT_FOCUS_GLOW_WIDTH,
            focus_glow_alpha: DEFAULT_FOCUS_GLOW_ALPHA,
            font_px: 13.0,
            char_aspect: DEFAULT_UI_CHAR_ASPECT,
        }
    }

    /// Catppuccin Mocha preset.
    #[must_use]
    pub fn catppuccin_mocha() -> Self {
        Self {
            bg_bar: Color::rgb_hex(0x181825, 0.96),
            bg_panel: Color::rgb_hex(0x1e1e2e, 0.96),
            bg_raised: Color::rgb_hex(0x313244, 0.98),
            bg_selected: Color::rgb_hex(0x45475a, 0.95),
            bg_scrim: Color::rgb_hex(0x11111b, 0.68),
            border_subtle: Color::rgb_hex(0x45475a, 0.55),
            border_focused: Color::rgb_hex(0x89b4fa, 0.92),
            border_urgent: Color::rgb_hex(0xf38ba8, 0.95),
            text_primary: Color::rgb_hex(0xcdd6f4, 1.0),
            text_muted: Color::rgb_hex(0xa6adc8, 1.0),
            accent: Color::rgb_hex(0x89b4fa, 1.0),
            ..Self::dark()
        }
    }

    /// Tokyo Night preset.
    #[must_use]
    pub fn tokyo_night() -> Self {
        Self {
            bg_bar: Color::rgb_hex(0x16161e, 0.96),
            bg_panel: Color::rgb_hex(0x1a1b26, 0.96),
            bg_raised: Color::rgb_hex(0x292e42, 0.98),
            bg_selected: Color::rgb_hex(0x283457, 0.95),
            bg_scrim: Color::rgb_hex(0x0f0f14, 0.68),
            border_subtle: Color::rgb_hex(0x3b4261, 0.55),
            border_focused: Color::rgb_hex(0x7aa2f7, 0.92),
            border_urgent: Color::rgb_hex(0xf7768e, 0.95),
            text_primary: Color::rgb_hex(0xc0caf5, 1.0),
            text_muted: Color::rgb_hex(0x787c99, 1.0),
            accent: Color::rgb_hex(0x7aa2f7, 1.0),
            ..Self::dark()
        }
    }

    /// Gruvbox Dark preset.
    #[must_use]
    pub fn gruvbox_dark() -> Self {
        Self {
            bg_bar: Color::rgb_hex(0x1d2021, 0.96),
            bg_panel: Color::rgb_hex(0x282828, 0.96),
            bg_raised: Color::rgb_hex(0x3c3836, 0.98),
            bg_selected: Color::rgb_hex(0x504945, 0.95),
            bg_scrim: Color::rgb_hex(0x141617, 0.68),
            border_subtle: Color::rgb_hex(0x504945, 0.60),
            border_focused: Color::rgb_hex(0xfabd2f, 0.92),
            border_urgent: Color::rgb_hex(0xfb4934, 0.95),
            text_primary: Color::rgb_hex(0xebdbb2, 1.0),
            text_muted: Color::rgb_hex(0xa89984, 1.0),
            accent: Color::rgb_hex(0xfe8019, 1.0),
            ..Self::dark()
        }
    }

    /// Nord preset.
    #[must_use]
    pub fn nord() -> Self {
        Self {
            bg_bar: Color::rgb_hex(0x2e3440, 0.96),
            bg_panel: Color::rgb_hex(0x3b4252, 0.96),
            bg_raised: Color::rgb_hex(0x434c5e, 0.98),
            bg_selected: Color::rgb_hex(0x4c566a, 0.95),
            bg_scrim: Color::rgb_hex(0x242933, 0.68),
            border_subtle: Color::rgb_hex(0x4c566a, 0.62),
            border_focused: Color::rgb_hex(0x88c0d0, 0.92),
            border_urgent: Color::rgb_hex(0xbf616a, 0.95),
            text_primary: Color::rgb_hex(0xeceff4, 1.0),
            text_muted: Color::rgb_hex(0xd8dee9, 0.78),
            accent: Color::rgb_hex(0x88c0d0, 1.0),
            ..Self::dark()
        }
    }

    /// Dracula preset.
    #[must_use]
    pub fn dracula() -> Self {
        Self {
            bg_bar: Color::rgb_hex(0x1e1f29, 0.96),
            bg_panel: Color::rgb_hex(0x282a36, 0.96),
            bg_raised: Color::rgb_hex(0x343746, 0.98),
            bg_selected: Color::rgb_hex(0x44475a, 0.95),
            bg_scrim: Color::rgb_hex(0x14151b, 0.68),
            border_subtle: Color::rgb_hex(0x44475a, 0.65),
            border_focused: Color::rgb_hex(0xbd93f9, 0.92),
            border_urgent: Color::rgb_hex(0xff5555, 0.95),
            text_primary: Color::rgb_hex(0xf8f8f2, 1.0),
            text_muted: Color::rgb_hex(0x9ca4c2, 1.0),
            accent: Color::rgb_hex(0xbd93f9, 1.0),
            ..Self::dark()
        }
    }

    /// Solarized Dark preset.
    #[must_use]
    pub fn solarized_dark() -> Self {
        Self {
            bg_bar: Color::rgb_hex(0x00212b, 0.96),
            bg_panel: Color::rgb_hex(0x002b36, 0.96),
            bg_raised: Color::rgb_hex(0x073642, 0.98),
            bg_selected: Color::rgb_hex(0x0d4756, 0.95),
            bg_scrim: Color::rgb_hex(0x00171f, 0.70),
            border_subtle: Color::rgb_hex(0x586e75, 0.55),
            border_focused: Color::rgb_hex(0x268bd2, 0.92),
            border_urgent: Color::rgb_hex(0xdc322f, 0.95),
            text_primary: Color::rgb_hex(0x93a1a1, 1.0),
            text_muted: Color::rgb_hex(0x657b83, 1.0),
            accent: Color::rgb_hex(0x2aa198, 1.0),
            ..Self::dark()
        }
    }

    /// Kanagawa preset.
    #[must_use]
    pub fn kanagawa() -> Self {
        Self {
            bg_bar: Color::rgb_hex(0x16161d, 0.96),
            bg_panel: Color::rgb_hex(0x1f1f28, 0.96),
            bg_raised: Color::rgb_hex(0x2a2a37, 0.98),
            bg_selected: Color::rgb_hex(0x2d4f67, 0.95),
            bg_scrim: Color::rgb_hex(0x111118, 0.68),
            border_subtle: Color::rgb_hex(0x54546d, 0.55),
            border_focused: Color::rgb_hex(0x7e9cd8, 0.92),
            border_urgent: Color::rgb_hex(0xff5d62, 0.95),
            text_primary: Color::rgb_hex(0xdcd7ba, 1.0),
            text_muted: Color::rgb_hex(0x938aa9, 1.0),
            accent: Color::rgb_hex(0x7e9cd8, 1.0),
            ..Self::dark()
        }
    }

    /// One Dark preset.
    #[must_use]
    pub fn one_dark() -> Self {
        Self {
            bg_bar: Color::rgb_hex(0x1e222a, 0.96),
            bg_panel: Color::rgb_hex(0x282c34, 0.96),
            bg_raised: Color::rgb_hex(0x2c313c, 0.98),
            bg_selected: Color::rgb_hex(0x3e4451, 0.95),
            bg_scrim: Color::rgb_hex(0x16191f, 0.68),
            border_subtle: Color::rgb_hex(0x4b5263, 0.58),
            border_focused: Color::rgb_hex(0x61afef, 0.92),
            border_urgent: Color::rgb_hex(0xe06c75, 0.95),
            text_primary: Color::rgb_hex(0xabb2bf, 1.0),
            text_muted: Color::rgb_hex(0x7f848e, 1.0),
            accent: Color::rgb_hex(0x61afef, 1.0),
            ..Self::dark()
        }
    }

    /// Rose Pine preset.
    #[must_use]
    pub fn rose_pine() -> Self {
        Self {
            bg_bar: Color::rgb_hex(0x14121d, 0.96),
            bg_panel: Color::rgb_hex(0x191724, 0.96),
            bg_raised: Color::rgb_hex(0x1f1d2e, 0.98),
            bg_selected: Color::rgb_hex(0x403d52, 0.95),
            bg_scrim: Color::rgb_hex(0x0f0e16, 0.68),
            border_subtle: Color::rgb_hex(0x403d52, 0.60),
            border_focused: Color::rgb_hex(0xc4a7e7, 0.92),
            border_urgent: Color::rgb_hex(0xeb6f92, 0.95),
            text_primary: Color::rgb_hex(0xe0def4, 1.0),
            text_muted: Color::rgb_hex(0x908caa, 1.0),
            accent: Color::rgb_hex(0xc4a7e7, 1.0),
            ..Self::dark()
        }
    }
}

/// Complete specification for one built-in Stage theme preset (canonical source shared by
/// `glyph-ui`, `glyph-host::live_config`, and Settings enum choices).
#[derive(Clone, Copy, Debug)]
pub struct ThemePresetSpec {
    pub name: &'static str,
    pub build_tokens: fn() -> ThemeTokens,
    pub clear_color: [f32; 4],
    pub floor_grid_color: [f32; 4],
    pub terminal_bg: [f32; 4],
    pub terminal_fg: [f32; 4],
    pub terminal_cursor: [f32; 4],
    pub terminal_selection_bg: [f32; 4],
    pub terminal_selection_fg: [f32; 4],
}

/// Canonical ordered registry of all 12 built-in Stage theme presets.
pub const THEME_PRESETS: [ThemePresetSpec; 12] = [
    ThemePresetSpec {
        name: "dark",
        build_tokens: ThemeTokens::dark,
        clear_color: [0.05, 0.06, 0.09, 1.0],
        floor_grid_color: [0.28, 0.32, 0.40, 0.5],
        terminal_bg: [0.04, 0.05, 0.07, 1.0],
        terminal_fg: [0.91, 0.93, 0.97, 1.0],
        terminal_cursor: [0.46, 0.70, 0.95, 1.0],
        terminal_selection_bg: [0.18, 0.25, 0.37, 0.92],
        terminal_selection_fg: [0.91, 0.93, 0.97, 1.0],
    },
    ThemePresetSpec {
        name: "high_contrast",
        build_tokens: ThemeTokens::high_contrast,
        clear_color: [0.01, 0.01, 0.02, 1.0],
        floor_grid_color: [0.48, 0.52, 0.62, 0.6],
        terminal_bg: [0.02, 0.02, 0.03, 1.0],
        terminal_fg: [1.0, 1.0, 1.0, 1.0],
        terminal_cursor: [0.35, 0.88, 1.0, 1.0],
        terminal_selection_bg: [0.14, 0.30, 0.56, 1.0],
        terminal_selection_fg: [1.0, 1.0, 1.0, 1.0],
    },
    ThemePresetSpec {
        name: "warm",
        build_tokens: ThemeTokens::warm,
        clear_color: [0.07, 0.06, 0.05, 1.0],
        floor_grid_color: [0.35, 0.31, 0.27, 0.5],
        terminal_bg: [0.09, 0.08, 0.07, 1.0],
        terminal_fg: [0.96, 0.93, 0.88, 1.0],
        terminal_cursor: [0.95, 0.70, 0.38, 1.0],
        terminal_selection_bg: [0.38, 0.27, 0.18, 0.98],
        terminal_selection_fg: [0.96, 0.93, 0.88, 1.0],
    },
    ThemePresetSpec {
        name: "catppuccin_mocha",
        build_tokens: ThemeTokens::catppuccin_mocha,
        clear_color: Color::rgb_hex(0x11111b, 1.0).0,
        floor_grid_color: Color::rgb_hex(0x45475a, 0.5).0,
        terminal_bg: Color::rgb_hex(0x1e1e2e, 1.0).0,
        terminal_fg: Color::rgb_hex(0xcdd6f4, 1.0).0,
        terminal_cursor: Color::rgb_hex(0xf5e0dc, 1.0).0,
        terminal_selection_bg: Color::rgb_hex(0x45475a, 0.95).0,
        terminal_selection_fg: Color::rgb_hex(0xcdd6f4, 1.0).0,
    },
    ThemePresetSpec {
        name: "tokyo_night",
        build_tokens: ThemeTokens::tokyo_night,
        clear_color: Color::rgb_hex(0x16161e, 1.0).0,
        floor_grid_color: Color::rgb_hex(0x3b4261, 0.5).0,
        terminal_bg: Color::rgb_hex(0x1a1b26, 1.0).0,
        terminal_fg: Color::rgb_hex(0xc0caf5, 1.0).0,
        terminal_cursor: Color::rgb_hex(0xc0caf5, 1.0).0,
        terminal_selection_bg: Color::rgb_hex(0x283457, 0.95).0,
        terminal_selection_fg: Color::rgb_hex(0xc0caf5, 1.0).0,
    },
    ThemePresetSpec {
        name: "gruvbox_dark",
        build_tokens: ThemeTokens::gruvbox_dark,
        clear_color: Color::rgb_hex(0x1d2021, 1.0).0,
        floor_grid_color: Color::rgb_hex(0x504945, 0.5).0,
        terminal_bg: Color::rgb_hex(0x282828, 1.0).0,
        terminal_fg: Color::rgb_hex(0xebdbb2, 1.0).0,
        terminal_cursor: Color::rgb_hex(0xfabd2f, 1.0).0,
        terminal_selection_bg: Color::rgb_hex(0x504945, 0.95).0,
        terminal_selection_fg: Color::rgb_hex(0xebdbb2, 1.0).0,
    },
    ThemePresetSpec {
        name: "nord",
        build_tokens: ThemeTokens::nord,
        clear_color: Color::rgb_hex(0x242933, 1.0).0,
        floor_grid_color: Color::rgb_hex(0x4c566a, 0.5).0,
        terminal_bg: Color::rgb_hex(0x2e3440, 1.0).0,
        terminal_fg: Color::rgb_hex(0xd8dee9, 1.0).0,
        terminal_cursor: Color::rgb_hex(0x88c0d0, 1.0).0,
        terminal_selection_bg: Color::rgb_hex(0x434c5e, 0.95).0,
        terminal_selection_fg: Color::rgb_hex(0xeceff4, 1.0).0,
    },
    ThemePresetSpec {
        name: "dracula",
        build_tokens: ThemeTokens::dracula,
        clear_color: Color::rgb_hex(0x1e1f29, 1.0).0,
        floor_grid_color: Color::rgb_hex(0x44475a, 0.5).0,
        terminal_bg: Color::rgb_hex(0x282a36, 1.0).0,
        terminal_fg: Color::rgb_hex(0xf8f8f2, 1.0).0,
        terminal_cursor: Color::rgb_hex(0xf8f8f2, 1.0).0,
        terminal_selection_bg: Color::rgb_hex(0x44475a, 0.95).0,
        terminal_selection_fg: Color::rgb_hex(0xf8f8f2, 1.0).0,
    },
    ThemePresetSpec {
        name: "solarized_dark",
        build_tokens: ThemeTokens::solarized_dark,
        clear_color: Color::rgb_hex(0x00212b, 1.0).0,
        floor_grid_color: Color::rgb_hex(0x586e75, 0.5).0,
        terminal_bg: Color::rgb_hex(0x002b36, 1.0).0,
        terminal_fg: Color::rgb_hex(0x839496, 1.0).0,
        terminal_cursor: Color::rgb_hex(0x93a1a1, 1.0).0,
        terminal_selection_bg: Color::rgb_hex(0x073642, 0.95).0,
        terminal_selection_fg: Color::rgb_hex(0x93a1a1, 1.0).0,
    },
    ThemePresetSpec {
        name: "kanagawa",
        build_tokens: ThemeTokens::kanagawa,
        clear_color: Color::rgb_hex(0x16161d, 1.0).0,
        floor_grid_color: Color::rgb_hex(0x54546d, 0.5).0,
        terminal_bg: Color::rgb_hex(0x1f1f28, 1.0).0,
        terminal_fg: Color::rgb_hex(0xdcd7ba, 1.0).0,
        terminal_cursor: Color::rgb_hex(0xc8c093, 1.0).0,
        terminal_selection_bg: Color::rgb_hex(0x2d4f67, 0.95).0,
        terminal_selection_fg: Color::rgb_hex(0xdcd7ba, 1.0).0,
    },
    ThemePresetSpec {
        name: "one_dark",
        build_tokens: ThemeTokens::one_dark,
        clear_color: Color::rgb_hex(0x1e222a, 1.0).0,
        floor_grid_color: Color::rgb_hex(0x4b5263, 0.5).0,
        terminal_bg: Color::rgb_hex(0x282c34, 1.0).0,
        terminal_fg: Color::rgb_hex(0xabb2bf, 1.0).0,
        terminal_cursor: Color::rgb_hex(0x528bff, 1.0).0,
        terminal_selection_bg: Color::rgb_hex(0x3e4451, 0.95).0,
        terminal_selection_fg: Color::rgb_hex(0xabb2bf, 1.0).0,
    },
    ThemePresetSpec {
        name: "rose_pine",
        build_tokens: ThemeTokens::rose_pine,
        clear_color: Color::rgb_hex(0x14121d, 1.0).0,
        floor_grid_color: Color::rgb_hex(0x403d52, 0.5).0,
        terminal_bg: Color::rgb_hex(0x191724, 1.0).0,
        terminal_fg: Color::rgb_hex(0xe0def4, 1.0).0,
        terminal_cursor: Color::rgb_hex(0xc4a7e7, 1.0).0,
        terminal_selection_bg: Color::rgb_hex(0x403d52, 0.95).0,
        terminal_selection_fg: Color::rgb_hex(0xe0def4, 1.0).0,
    },
];

/// Look up a built-in [`ThemePresetSpec`] by case-insensitive name.
#[must_use]
pub fn theme_preset_by_name(name: &str) -> Option<&'static ThemePresetSpec> {
    let key = name.trim();
    THEME_PRESETS
        .iter()
        .find(|spec| spec.name.eq_ignore_ascii_case(key))
}

/// Current wire schema version for [`ResolvedTheme`].
pub const THEME_SCHEMA_VER: u16 = 1;

const fn default_theme_schema_ver() -> u16 {
    THEME_SCHEMA_VER
}

const fn default_clear_color() -> [f32; 4] {
    THEME_PRESETS[0].clear_color
}

/// Sparse token overlay applied atop a resolved base theme.
///
/// Every `None` field inherits from the base; `Some(v)` overrides that token.
/// Deliberately omits `deny_unknown_fields` for forward-compatible config and wire decoding.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct ThemePatch {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub clear_color: Option<Color>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub bg_bar: Option<Color>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub bg_panel: Option<Color>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub bg_raised: Option<Color>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub bg_selected: Option<Color>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub bg_scrim: Option<Color>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub border_subtle: Option<Color>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub border_focused: Option<Color>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub border_urgent: Option<Color>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub text_primary: Option<Color>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub text_muted: Option<Color>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub accent: Option<Color>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub radius_sm: Option<f32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub radius_md: Option<f32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub spacing: Option<f32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub font_px: Option<f32>,
}

impl ThemePatch {
    /// Identity helper: keeps all base surfaces and text, re-tinting `accent` and `border_focused`.
    #[must_use]
    pub fn accent(color: Color) -> Self {
        Self {
            accent: Some(color),
            border_focused: Some(color.with_alpha(0.88)),
            ..Self::default()
        }
    }

    /// Returns `true` when every override slot is `None`.
    #[must_use]
    pub const fn is_empty(&self) -> bool {
        self.clear_color.is_none()
            && self.bg_bar.is_none()
            && self.bg_panel.is_none()
            && self.bg_raised.is_none()
            && self.bg_selected.is_none()
            && self.bg_scrim.is_none()
            && self.border_subtle.is_none()
            && self.border_focused.is_none()
            && self.border_urgent.is_none()
            && self.text_primary.is_none()
            && self.text_muted.is_none()
            && self.accent.is_none()
            && self.radius_sm.is_none()
            && self.radius_md.is_none()
            && self.spacing.is_none()
            && self.font_px.is_none()
    }

    /// Apply sparse overrides onto `(base, clear_color)`, sanitizing color channels and numeric
    /// bounds while preserving `base.char_aspect`.
    #[must_use]
    pub fn apply_to(&self, base: &ThemeTokens, clear: [f32; 4]) -> (ThemeTokens, [f32; 4]) {
        let mut tokens = base.clone();
        let mut out_clear = crate::draw::clean_color(clear);

        let clean = |c: Color| Color(crate::draw::clean_color(c.0));
        if let Some(c) = self.clear_color {
            out_clear = crate::draw::clean_color(c.0);
        }
        if let Some(c) = self.bg_bar {
            tokens.bg_bar = clean(c);
        }
        if let Some(c) = self.bg_panel {
            tokens.bg_panel = clean(c);
        }
        if let Some(c) = self.bg_raised {
            tokens.bg_raised = clean(c);
        }
        if let Some(c) = self.bg_selected {
            tokens.bg_selected = clean(c);
        }
        if let Some(c) = self.bg_scrim {
            tokens.bg_scrim = clean(c);
        }
        if let Some(c) = self.border_subtle {
            tokens.border_subtle = clean(c);
        }
        if let Some(c) = self.border_focused {
            tokens.border_focused = clean(c);
        }
        if let Some(c) = self.border_urgent {
            tokens.border_urgent = clean(c);
        }
        if let Some(c) = self.text_primary {
            tokens.text_primary = clean(c);
        }
        if let Some(c) = self.text_muted {
            tokens.text_muted = clean(c);
        }
        if let Some(c) = self.accent {
            tokens.accent = clean(c);
        }
        if let Some(v) = self
            .radius_sm
            .filter(|v| v.is_finite() && (0.0..=1e4).contains(v))
        {
            tokens.radius_sm = v;
        }
        if let Some(v) = self
            .radius_md
            .filter(|v| v.is_finite() && (0.0..=1e4).contains(v))
        {
            tokens.radius_md = v;
        }
        if let Some(v) = self
            .spacing
            .filter(|v| v.is_finite() && (0.0..=1e4).contains(v))
        {
            tokens.spacing = v;
        }
        if let Some(v) = self
            .font_px
            .filter(|v| v.is_finite() && *v > 0.0 && *v <= 1e3)
        {
            tokens.font_px = v;
        }
        tokens.char_aspect = base.char_aspect;
        (tokens, out_clear)
    }
}

/// How an application derives its active theme relative to the desktop base truth.
///
/// Deliberately omits `deny_unknown_fields` for forward compatibility.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(tag = "mode", rename_all = "snake_case")]
pub enum ThemePreference {
    /// Follow the desktop base theme, then overlay a sparse per-app identity patch.
    FollowWithPatch {
        #[serde(default)]
        patch: ThemePatch,
    },
    /// Pin a specific named preset (ignoring desktop theme changes), with optional sparse patch.
    Preset {
        name: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        patch: Option<ThemePatch>,
    },
    /// Follow the desktop base theme verbatim (also serves as forward-compatible fallback for
    /// unknown `mode` tags from newer producers).
    #[default]
    #[serde(other)]
    FollowDesktop,
}

impl ThemePreference {
    /// Returns the attached sparse patch, if any.
    #[must_use]
    pub fn patch(&self) -> Option<&ThemePatch> {
        match self {
            Self::FollowDesktop => None,
            Self::FollowWithPatch { patch } => Some(patch),
            Self::Preset { patch, .. } => patch.as_ref(),
        }
    }

    /// Returns `true` when this preference carries a non-empty [`ThemePatch`].
    #[must_use]
    pub fn has_patch(&self) -> bool {
        self.patch().is_some_and(|p| !p.is_empty())
    }
}

/// Complete host-resolved theme snapshot carried in `SurfaceEnv`, `HelloAck`, and `ThemeUpdate`.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ResolvedTheme {
    #[serde(default = "default_theme_schema_ver")]
    pub schema_ver: u16,
    #[serde(default)]
    pub preset_name: String,
    #[serde(default)]
    pub tokens: ThemeTokens,
    #[serde(default = "default_clear_color")]
    pub clear_color: [f32; 4],
}

impl Default for ResolvedTheme {
    fn default() -> Self {
        Self::builtin_dark()
    }
}

impl ResolvedTheme {
    /// Built-in deterministic dark theme (`THEME_PRESETS[0]`, zero disk I/O).
    #[must_use]
    pub fn builtin_dark() -> Self {
        let spec = &THEME_PRESETS[0];
        Self {
            schema_ver: THEME_SCHEMA_VER,
            preset_name: spec.name.to_owned(),
            tokens: (spec.build_tokens)(),
            clear_color: spec.clear_color,
        }
    }

    /// Build a [`ResolvedTheme`] from a named built-in preset (`THEME_PRESETS`).
    #[must_use]
    pub fn from_preset(name: &str) -> Option<Self> {
        let spec = theme_preset_by_name(name)?;
        Some(Self {
            schema_ver: THEME_SCHEMA_VER,
            preset_name: spec.name.to_owned(),
            tokens: (spec.build_tokens)(),
            clear_color: spec.clear_color,
        })
    }
}

/// Resolved desktop theme base extracted from `stage.json` (or pushed via host `ThemeUpdate`).
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct DesktopThemeBase {
    pub preset_name: String,
    pub tokens: ThemeTokens,
    pub clear_color: [f32; 4],
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub font_family: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub font_weight: Option<f32>,
}

impl Default for DesktopThemeBase {
    fn default() -> Self {
        Self::builtin_dark()
    }
}

impl DesktopThemeBase {
    /// Built-in deterministic dark desktop base (`THEME_PRESETS[0]`, zero disk I/O).
    #[must_use]
    pub fn builtin_dark() -> Self {
        let spec = &THEME_PRESETS[0];
        Self {
            preset_name: spec.name.to_owned(),
            tokens: (spec.build_tokens)(),
            clear_color: spec.clear_color,
            font_family: None,
            font_weight: None,
        }
    }

    /// Build a desktop base from a named built-in preset (`THEME_PRESETS`).
    #[must_use]
    pub fn from_preset_name(name: &str) -> Option<Self> {
        let spec = theme_preset_by_name(name)?;
        Some(Self {
            preset_name: spec.name.to_owned(),
            tokens: (spec.build_tokens)(),
            clear_color: spec.clear_color,
            font_family: None,
            font_weight: None,
        })
    }
}

fn parse_valid_color(val: &serde_json::Value, key: &str) -> Result<Color, String> {
    let color: Color =
        serde_json::from_value(val.clone()).map_err(|e| format!("invalid {key}: {e}"))?;
    if color
        .0
        .iter()
        .any(|c| !c.is_finite() || !(0.0..=1.0).contains(c))
    {
        return Err(format!("{key} channels must be finite and in 0.0..=1.0"));
    }
    Ok(color)
}

fn parse_valid_f32(
    val: &serde_json::Value,
    key: &str,
    min: f32,
    max: f32,
    min_exclusive: bool,
) -> Result<f32, String> {
    let Some(num) = val.as_f64() else {
        return Err(format!("invalid {key}: expected a number (got {val})"));
    };
    let v = num as f32;
    let above_min = if min_exclusive { v > min } else { v >= min };
    if !v.is_finite() || !above_min || v > max {
        let cmp = if min_exclusive { ">" } else { ">=" };
        return Err(format!(
            "{key} must be finite, {cmp} {min}, and <= {max} (got {num})"
        ));
    }
    Ok(v)
}

/// Single shared pure resolver extracting [`DesktopThemeBase`] from a Stage config JSON object.
///
/// Called by both `glyph-host` (`stage.json` / `StageConfigPatch`) and standalone `glyph-app`
/// watchers so preset lookup, `theme.*` overrides, `compose.clear_color`, and desktop font
/// preferences never drift. Unknown keys are ignored for forward compatibility, and `null` leaf
/// values leave the base token unchanged.
pub fn resolve_desktop_theme_json(val: &serde_json::Value) -> Result<DesktopThemeBase, String> {
    let Some(root) = val.as_object() else {
        return Err("invalid desktop theme JSON: expected a JSON object".to_owned());
    };

    let spec = match root.get("theme_preset") {
        None | Some(serde_json::Value::Null) => &THEME_PRESETS[0],
        Some(serde_json::Value::String(name)) => theme_preset_by_name(name).ok_or_else(|| {
            let names: Vec<&str> = THEME_PRESETS.iter().map(|s| s.name).collect();
            format!(
                "unknown theme_preset '{}' (expected one of: {})",
                name.trim().to_ascii_lowercase(),
                names.join(", ")
            )
        })?,
        Some(other) => {
            return Err(format!(
                "invalid theme_preset: expected string (got {other})"
            ));
        }
    };

    let mut tokens = (spec.build_tokens)();
    let mut clear_color = spec.clear_color;
    let mut font_family = None;
    let mut font_weight = None;

    match root.get("theme") {
        None | Some(serde_json::Value::Null) => {}
        Some(serde_json::Value::Object(theme_map)) => {
            for (k, v) in theme_map {
                if v.is_null() {
                    continue;
                }
                match k.as_str() {
                    "bg_bar" => tokens.bg_bar = parse_valid_color(v, "theme.bg_bar")?,
                    "bg_panel" => tokens.bg_panel = parse_valid_color(v, "theme.bg_panel")?,
                    "bg_raised" => tokens.bg_raised = parse_valid_color(v, "theme.bg_raised")?,
                    "bg_selected" => {
                        tokens.bg_selected = parse_valid_color(v, "theme.bg_selected")?;
                    }
                    "bg_scrim" => tokens.bg_scrim = parse_valid_color(v, "theme.bg_scrim")?,
                    "border_subtle" => {
                        tokens.border_subtle = parse_valid_color(v, "theme.border_subtle")?;
                    }
                    "border_focused" => {
                        tokens.border_focused = parse_valid_color(v, "theme.border_focused")?;
                    }
                    "border_urgent" => {
                        tokens.border_urgent = parse_valid_color(v, "theme.border_urgent")?;
                    }
                    "text_primary" => {
                        tokens.text_primary = parse_valid_color(v, "theme.text_primary")?;
                    }
                    "text_muted" => tokens.text_muted = parse_valid_color(v, "theme.text_muted")?,
                    "accent" => tokens.accent = parse_valid_color(v, "theme.accent")?,
                    "radius_sm" => {
                        tokens.radius_sm = parse_valid_f32(v, "theme.radius_sm", 0.0, 1e4, false)?;
                    }
                    "radius_md" => {
                        tokens.radius_md = parse_valid_f32(v, "theme.radius_md", 0.0, 1e4, false)?;
                    }
                    "spacing" => {
                        tokens.spacing = parse_valid_f32(v, "theme.spacing", 0.0, 1e4, false)?;
                    }
                    "titlebar_height" => {
                        tokens.titlebar_height =
                            parse_valid_f32(v, "theme.titlebar_height", 0.0, 1e4, true)?;
                    }
                    "border_width" => {
                        tokens.border_width =
                            parse_valid_f32(v, "theme.border_width", 0.0, 1e4, false)?;
                    }
                    "focus_border_width" => {
                        tokens.focus_border_width =
                            parse_valid_f32(v, "theme.focus_border_width", 0.0, 64.0, false)?;
                    }
                    "focus_glow_width" => {
                        tokens.focus_glow_width =
                            parse_valid_f32(v, "theme.focus_glow_width", 0.0, 128.0, false)?;
                    }
                    "focus_glow_alpha" => {
                        tokens.focus_glow_alpha =
                            parse_valid_f32(v, "theme.focus_glow_alpha", 0.0, 1.0, false)?;
                    }
                    "font_px" => {
                        tokens.font_px = parse_valid_f32(v, "theme.font_px", 0.0, 1e3, true)?;
                    }
                    _ => {}
                }
            }
        }
        Some(other) => {
            return Err(format!("invalid theme: expected JSON object (got {other})"));
        }
    }

    match root.get("compose") {
        None | Some(serde_json::Value::Null) => {}
        Some(serde_json::Value::Object(compose_map)) => {
            if let Some(v) = compose_map.get("clear_color").filter(|v| !v.is_null()) {
                clear_color = parse_valid_color(v, "compose.clear_color")?.0;
            }
            if let Some(v) = compose_map.get("font_family").filter(|v| !v.is_null()) {
                let Some(s) = v.as_str() else {
                    return Err(format!(
                        "invalid compose.font_family: expected string (got {v})"
                    ));
                };
                font_family = Some(s.to_owned());
            }
            if let Some(v) = compose_map.get("font_weight").filter(|v| !v.is_null()) {
                font_weight = Some(parse_valid_f32(
                    v,
                    "compose.font_weight",
                    200.0,
                    800.0,
                    false,
                )?);
            }
        }
        Some(other) => {
            return Err(format!(
                "invalid compose: expected JSON object (got {other})"
            ));
        }
    }

    Ok(DesktopThemeBase {
        preset_name: spec.name.to_owned(),
        tokens,
        clear_color,
        font_family,
        font_weight,
    })
}

/// Host-side theme state combining desktop base truth, per-app [`ThemePreference`], ephemeral CLI
/// `--theme` override, and live compositor `char_aspect` into a cached [`ResolvedTheme`].
#[derive(Clone, Debug, PartialEq)]
pub struct ThemeState {
    desktop_base: DesktopThemeBase,
    app_default_pref: ThemePreference,
    pref: ThemePreference,
    cli_override: Option<String>,
    char_aspect: f32,
    active: ResolvedTheme,
}

impl Default for ThemeState {
    fn default() -> Self {
        Self::new(
            DesktopThemeBase::builtin_dark(),
            ThemePreference::FollowDesktop,
            ThemePreference::FollowDesktop,
            None,
        )
    }
}

impl ThemeState {
    /// Construct a [`ThemeState`] from desktop base truth, compiled-in app default preference,
    /// active per-app preference, and optional ephemeral CLI `--theme` override.
    #[must_use]
    pub fn new(
        desktop_base: DesktopThemeBase,
        app_default_pref: ThemePreference,
        pref: ThemePreference,
        cli_override: Option<String>,
    ) -> Self {
        let mut state = Self {
            desktop_base,
            app_default_pref,
            pref,
            cli_override,
            char_aspect: DEFAULT_UI_CHAR_ASPECT,
            active: ResolvedTheme::builtin_dark(),
        };
        state.active = state.compute_resolved();
        state
    }

    /// Construct a [`ThemeState`] with `pref` as both the app default and active preference.
    #[must_use]
    pub fn from_desktop_and_pref(desktop_base: DesktopThemeBase, pref: ThemePreference) -> Self {
        Self::new(desktop_base, pref.clone(), pref, None)
    }

    /// Currently resolved active theme (with `char_aspect` stamped).
    #[must_use]
    pub const fn resolved(&self) -> &ResolvedTheme {
        &self.active
    }

    /// Active [`ThemeTokens`] (with `char_aspect` stamped).
    #[must_use]
    pub const fn tokens(&self) -> &ThemeTokens {
        &self.active.tokens
    }

    /// Active sRGB clear color.
    #[must_use]
    pub const fn clear_color(&self) -> [f32; 4] {
        self.active.clear_color
    }

    /// Active theme preset name.
    #[must_use]
    pub fn active_theme_name(&self) -> &str {
        &self.active.preset_name
    }

    /// Current desktop base truth.
    #[must_use]
    pub const fn desktop_base(&self) -> &DesktopThemeBase {
        &self.desktop_base
    }

    /// Current desktop base preset name.
    #[must_use]
    pub fn desktop_theme_name(&self) -> &str {
        &self.desktop_base.preset_name
    }

    /// Active per-app [`ThemePreference`].
    #[must_use]
    pub const fn preference(&self) -> &ThemePreference {
        &self.pref
    }

    /// Compiled-in default [`ThemePreference`] for this app.
    #[must_use]
    pub const fn app_default_preference(&self) -> &ThemePreference {
        &self.app_default_pref
    }

    /// Ephemeral CLI `--theme` override, if active.
    #[must_use]
    pub fn cli_override(&self) -> Option<&str> {
        self.cli_override.as_deref()
    }

    /// Whether either the app's compiled-in default or active preference defines a non-empty patch.
    #[must_use]
    pub fn has_app_patch(&self) -> bool {
        self.app_default_pref.has_patch() || self.pref.has_patch()
    }

    /// Stamp compositor `char_aspect` onto the resolved tokens. Returns `true` if `char_aspect`
    /// changed.
    pub fn set_char_aspect(&mut self, char_aspect: f32) -> bool {
        if !(char_aspect.is_finite() && char_aspect > 0.1 && char_aspect <= 2.0) {
            return false;
        }
        let changed = (self.char_aspect - char_aspect).abs() > 1e-6;
        self.char_aspect = char_aspect;
        self.active.tokens = self.active.tokens.clone().with_char_aspect(char_aspect);
        changed
    }

    /// Update the cached desktop base truth. Always retains the latest desktop base, returning
    /// `true` only when the effective active [`ResolvedTheme`] actually changed (pinned presets
    /// and CLI overrides stay quiet and return `false`).
    pub fn set_desktop_base(&mut self, base: DesktopThemeBase) -> bool {
        self.desktop_base = base;
        self.recompute()
    }

    /// Update the per-app [`ThemePreference`] (clearing any ephemeral CLI override so interactive
    /// selection takes effect immediately). Returns `true` if the resolved theme changed.
    pub fn set_preference(&mut self, pref: ThemePreference) -> bool {
        self.cli_override = None;
        self.pref = pref;
        self.recompute()
    }

    /// Set or clear an ephemeral CLI `--theme` override. Returns `true` if the resolved theme
    /// changed.
    pub fn set_cli_override(&mut self, preset: Option<String>) -> bool {
        self.cli_override = preset;
        self.recompute()
    }

    /// Advance to the next built-in preset in [`THEME_PRESETS`] as a pinned preset preference,
    /// preserving any active [`ThemePatch`] and returning the newly active preset name.
    pub fn cycle_preset(&mut self) -> &str {
        let cur_idx = THEME_PRESETS
            .iter()
            .position(|p| p.name.eq_ignore_ascii_case(&self.active.preset_name))
            .unwrap_or(0);
        let next = THEME_PRESETS[(cur_idx + 1) % THEME_PRESETS.len()].name;
        let patch = self.pref.patch().cloned();
        self.set_preference(ThemePreference::Preset {
            name: next.to_owned(),
            patch,
        });
        &self.active.preset_name
    }

    fn recompute(&mut self) -> bool {
        let next = self.compute_resolved();
        let changed = next != self.active;
        self.active = next;
        changed
    }

    fn compute_resolved(&self) -> ResolvedTheme {
        let (preset_name, tokens, clear_color) =
            if let Some(spec) = self.cli_override.as_deref().and_then(theme_preset_by_name) {
                (
                    spec.name.to_owned(),
                    (spec.build_tokens)(),
                    spec.clear_color,
                )
            } else {
                match &self.pref {
                    ThemePreference::FollowDesktop => (
                        self.desktop_base.preset_name.clone(),
                        self.desktop_base.tokens.clone(),
                        self.desktop_base.clear_color,
                    ),
                    ThemePreference::FollowWithPatch { patch } => {
                        let (t, c) = patch
                            .apply_to(&self.desktop_base.tokens, self.desktop_base.clear_color);
                        (self.desktop_base.preset_name.clone(), t, c)
                    }
                    ThemePreference::Preset { name, patch } => {
                        let spec = theme_preset_by_name(name).unwrap_or(&THEME_PRESETS[0]);
                        let base_tokens = (spec.build_tokens)();
                        let (t, c) = match patch {
                            Some(p) => p.apply_to(&base_tokens, spec.clear_color),
                            None => (base_tokens, spec.clear_color),
                        };
                        (spec.name.to_owned(), t, c)
                    }
                }
            };
        ResolvedTheme {
            schema_ver: THEME_SCHEMA_VER,
            preset_name,
            tokens: tokens.with_char_aspect(self.char_aspect),
            clear_color,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hex_color_parsing_and_roundtrip() {
        let rgb = Color::parse_hex("#38bdf8").expect("parse 6-digit hex");
        assert!((rgb.0[0] - 0x38 as f32 / 255.0).abs() < 1e-5);
        assert!((rgb.0[1] - 0xbd as f32 / 255.0).abs() < 1e-5);
        assert!((rgb.0[2] - 0xf8 as f32 / 255.0).abs() < 1e-5);
        assert!((rgb.0[3] - 1.0).abs() < 1e-5);
        assert_eq!(rgb.to_hex(), "#38bdf8");

        let rgba = Color::parse_hex("#11223380").expect("parse 8-digit hex");
        assert!((rgba.0[3] - 0x80 as f32 / 255.0).abs() < 1e-5);
        assert_eq!(rgba.to_hex(), "#11223380");

        assert!(Color::parse_hex("38bdf8").is_err());
        assert!(Color::parse_hex("#fff").is_err());
        assert!(Color::parse_hex("#zzzzzz").is_err());
    }

    #[test]
    fn presets_are_distinct_and_well_formed() {
        let all = [
            ThemeTokens::dark(),
            ThemeTokens::high_contrast(),
            ThemeTokens::warm(),
            ThemeTokens::catppuccin_mocha(),
            ThemeTokens::tokyo_night(),
            ThemeTokens::gruvbox_dark(),
            ThemeTokens::nord(),
            ThemeTokens::dracula(),
            ThemeTokens::solarized_dark(),
            ThemeTokens::kanagawa(),
            ThemeTokens::one_dark(),
            ThemeTokens::rose_pine(),
        ];
        assert_eq!(ThemeTokens::default(), all[0]);
        for i in 0..all.len() {
            for j in (i + 1)..all.len() {
                assert_ne!(all[i], all[j], "preset {i} and {j} must differ");
            }
        }

        for theme in &all {
            assert!(theme.titlebar_height > 0.0);
            assert!(theme.font_px > 0.0);
            for c in [
                theme.bg_bar,
                theme.bg_panel,
                theme.bg_raised,
                theme.bg_selected,
                theme.bg_scrim,
                theme.border_subtle,
                theme.border_focused,
                theme.border_urgent,
                theme.text_primary,
                theme.text_muted,
                theme.accent,
            ] {
                for ch in c.0 {
                    assert!(ch.is_finite() && (0.0..=1.0).contains(&ch));
                }
            }
        }
    }

    #[test]
    fn hsv_round_trip_and_non_finite_sanitization() {
        for sample in [
            Color::rgba(0.95, 0.25, 0.15, 0.8),
            Color::rgba(0.20, 0.82, 0.44, 1.0),
            Color::rgba(0.18, 0.42, 0.96, 0.5),
            Color::rgba(0.5, 0.5, 0.5, 1.0),
            Color::rgba(0.0, 0.0, 0.0, 1.0),
        ] {
            let [h, s, v] = sample.to_hsv();
            let back = Color::from_hsv(h, s, v, sample.0[3]);
            for i in 0..4 {
                assert!(
                    (back.0[i] - sample.0[i]).abs() < 1e-4,
                    "channel {i} drifted: {sample:?} -> [{h},{s},{v}] -> {back:?}"
                );
            }
        }
        let clean = Color::from_hsv(f32::NAN, -2.0, 5.0, f32::INFINITY);
        assert!(clean
            .0
            .iter()
            .all(|c| c.is_finite() && (0.0..=1.0).contains(c)));
        let hsv_bad = Color::rgba(f32::NAN, f32::INFINITY, -1.0, 1.0).to_hsv();
        assert!(hsv_bad.iter().all(|c| c.is_finite()));
    }

    #[test]
    fn theme_preset_registry_names_are_unique_and_lookup_is_case_insensitive() {
        assert_eq!(THEME_PRESETS.len(), 12);
        assert_eq!(THEME_PRESETS[0].name, "dark");
        assert!(theme_preset_by_name("  Tokyo_Night ").is_some());
        assert!(theme_preset_by_name("nonexistent").is_none());
        for (i, a) in THEME_PRESETS.iter().enumerate() {
            let tokens = (a.build_tokens)();
            assert!(tokens.font_px > 0.0);
            for b in &THEME_PRESETS[i + 1..] {
                assert_ne!(a.name, b.name);
            }
        }
    }

    #[test]
    fn oklab_oklch_display_p3_and_contrast_round_trip_across_all_presets() {
        for preset in THEME_PRESETS {
            let tokens = (preset.build_tokens)();
            for sample in [
                tokens.bg_panel,
                tokens.border_focused,
                tokens.border_urgent,
                tokens.text_primary,
                tokens.accent,
            ] {
                let back = Color::from_oklab(sample.to_oklab(), sample.0[3]);
                let back_lch = Color::from_oklch(sample.to_oklch(), sample.0[3]);
                let back_p3 =
                    Color::from_display_p3_linear(sample.to_display_p3_linear(), sample.0[3]);
                for i in 0..4 {
                    assert!(
                        (back.0[i] - sample.0[i]).abs() < 1e-4,
                        "{} oklab round-trip drifted on ch {i}",
                        preset.name
                    );
                    assert!(
                        (back_lch.0[i] - sample.0[i]).abs() < 1e-4,
                        "{} oklch round-trip drifted on ch {i}",
                        preset.name
                    );
                    assert!(
                        (back_p3.0[i] - sample.0[i]).abs() < 1e-4,
                        "{} p3 round-trip drifted on ch {i}",
                        preset.name
                    );
                }
            }
            // Text primary must retain strong contrast over panel background across presets.
            assert!(
                tokens.text_primary.contrast_ratio(tokens.bg_panel) > 4.5,
                "{} text/panel contrast unexpectedly low",
                preset.name
            );
        }

        // Perceptual OKLab mix endpoints and lightness monotonicity.
        let a = Color::rgb_hex(0x1e1e2e, 0.5);
        let b = Color::rgb_hex(0x89b4fa, 1.0);
        let mid = a.mix_oklab(b, 0.5);
        assert!((mid.0[3] - 0.75).abs() < 1e-5);
        assert!(mid.to_oklab().l > a.to_oklab().l && mid.to_oklab().l < b.to_oklab().l);

        // Brighter adjustment increases OKLab lightness cleanly.
        let hover = a.adjust_oklab(0.08, 1.0, 0.0);
        assert!(hover.to_oklab().l > a.to_oklab().l + 0.05);

        // Black vs white contrast ratio is 21.0.
        let ratio = Color::rgba(1.0, 1.0, 1.0, 1.0).contrast_ratio(Color::rgba(0.0, 0.0, 0.0, 1.0));
        assert!((ratio - 21.0).abs() < 1e-4, "bw contrast={ratio}");
    }

    #[test]
    fn theme_tokens_serde_defaults_and_forward_compat() {
        let empty: ThemeTokens = serde_json::from_str("{}").expect("empty ThemeTokens defaults");
        assert_eq!(empty, ThemeTokens::dark());
        assert_eq!(empty.char_aspect, DEFAULT_UI_CHAR_ASPECT);

        let partial: ThemeTokens = serde_json::from_str(
            r##"{"accent": "#34d399", "font_px": 15.0, "future_token_v2": 99}"##,
        )
        .expect("partial ThemeTokens with unknown keys");
        assert_eq!(partial.accent, Color::parse_hex("#34d399").unwrap());
        assert_eq!(partial.font_px, 15.0);
        assert_eq!(partial.bg_panel, ThemeTokens::dark().bg_panel);
        assert_eq!(partial.char_aspect, DEFAULT_UI_CHAR_ASPECT);
    }

    #[test]
    fn theme_patch_and_preference_round_trip_and_sanitize() {
        assert!(ThemePatch::default().is_empty());
        let green = Color::rgb_hex(0x34d399, 1.0);
        let patch = ThemePatch::accent(green);
        assert!(!patch.is_empty());
        assert_eq!(patch.accent, Some(green));
        assert_eq!(patch.border_focused, Some(green.with_alpha(0.88)));

        // Sanitization & char_aspect preservation.
        let base = ThemeTokens::tokyo_night().with_char_aspect(0.61);
        let dirty_patch = ThemePatch {
            clear_color: Some(Color::rgba(2.0, -1.0, f32::NAN, 1.0)),
            accent: Some(green),
            radius_sm: Some(-4.0),
            radius_md: Some(12.0),
            spacing: Some(f32::INFINITY),
            font_px: Some(0.0),
            ..ThemePatch::default()
        };
        let (patched, clear) = dirty_patch.apply_to(&base, [0.1, 0.2, 0.3, 1.0]);
        assert_eq!(clear, [1.0, 0.0, 0.0, 1.0]);
        assert_eq!(patched.accent, green);
        assert_eq!(patched.radius_sm, base.radius_sm); // negative ignored
        assert_eq!(patched.radius_md, 12.0);
        assert_eq!(patched.spacing, base.spacing); // inf ignored
        assert_eq!(patched.font_px, base.font_px); // 0.0 ignored
        assert_eq!(patched.char_aspect, 0.61);

        // Forward compatibility: unknown keys in ThemePatch & ThemePreference never fail.
        let patch_from_future: ThemePatch =
            serde_json::from_str(r##"{"accent":"#ff00aa","future_glow":true}"##)
                .expect("ThemePatch ignores unknown keys");
        assert_eq!(
            patch_from_future.accent,
            Some(Color::parse_hex("#ff00aa").unwrap())
        );

        let pref_from_future: ThemePreference = serde_json::from_str(
            r##"{"mode":"follow_with_patch","patch":{"accent":"#00ff88","x":1},"extra_v2":"ok"}"##,
        )
        .expect("ThemePreference ignores unknown keys");
        assert!(pref_from_future.has_patch());

        for pref in [
            ThemePreference::FollowDesktop,
            ThemePreference::FollowWithPatch {
                patch: ThemePatch::accent(green),
            },
            ThemePreference::Preset {
                name: "nord".into(),
                patch: Some(ThemePatch {
                    spacing: Some(10.0),
                    ..ThemePatch::default()
                }),
            },
        ] {
            let s = serde_json::to_string(&pref).unwrap();
            let back: ThemePreference = serde_json::from_str(&s).unwrap();
            assert_eq!(back, pref);
        }

        let rt: ResolvedTheme = serde_json::from_str("{}").expect("empty ResolvedTheme");
        assert_eq!(rt.schema_ver, THEME_SCHEMA_VER);
        assert_eq!(rt.tokens, ThemeTokens::dark());
        assert_eq!(rt.clear_color, THEME_PRESETS[0].clear_color);
    }

    #[test]
    fn resolve_desktop_theme_json_merges_presets_overrides_and_rejects_bad_values() {
        let empty = resolve_desktop_theme_json(&serde_json::json!({})).expect("empty object");
        assert_eq!(empty, DesktopThemeBase::builtin_dark());

        let doc = serde_json::json!({
            "theme_preset": "Tokyo_Night",
            "theme": {
                "accent": "#ff5500",
                "spacing": 10.0,
                "font_px": null,
                "unknown_future_key": 42
            },
            "compose": {
                "clear_color": "#101820",
                "font_family": "monaspace-argon",
                "font_weight": 600.0,
                "floor_grid": false
            },
            "wm": { "gap": 12.0 }
        });
        let base = resolve_desktop_theme_json(&doc).expect("valid desktop theme json");
        assert_eq!(base.preset_name, "tokyo_night");
        assert_eq!(base.tokens.bg_panel, ThemeTokens::tokyo_night().bg_panel);
        assert_eq!(base.tokens.accent, Color::parse_hex("#ff5500").unwrap());
        assert_eq!(base.tokens.spacing, 10.0);
        assert_eq!(base.tokens.font_px, ThemeTokens::tokyo_night().font_px);
        assert_eq!(base.clear_color, Color::parse_hex("#101820").unwrap().0);
        assert_eq!(base.font_family.as_deref(), Some("monaspace-argon"));
        assert_eq!(base.font_weight, Some(600.0));

        // Rejections name the offending key.
        assert!(resolve_desktop_theme_json(&serde_json::json!(42)).is_err());
        let err = resolve_desktop_theme_json(&serde_json::json!({"theme_preset": "bogus"}))
            .expect_err("unknown preset");
        assert!(err.contains("bogus"));
        let err = resolve_desktop_theme_json(&serde_json::json!({"theme": {"font_px": 0.0}}))
            .expect_err("zero font_px");
        assert!(err.contains("font_px"));
        let err = resolve_desktop_theme_json(
            &serde_json::json!({"compose": {"clear_color": [2.0, 0.0, 0.0, 1.0]}}),
        )
        .expect_err("out of range clear_color");
        assert!(err.contains("clear_color"));
        let err = resolve_desktop_theme_json(&serde_json::json!({"compose": {"font_weight": 950}}))
            .expect_err("out of range font_weight");
        assert!(err.contains("font_weight"));
    }

    #[test]
    fn theme_state_enforces_precedence_quiet_cache_and_char_aspect() {
        let green = Color::rgb_hex(0x34d399, 1.0);
        let app_default = ThemePreference::FollowWithPatch {
            patch: ThemePatch::accent(green),
        };
        let mut st = ThemeState::new(
            DesktopThemeBase::builtin_dark(),
            app_default.clone(),
            app_default.clone(),
            Some("nord".into()),
        );
        assert!(st.set_char_aspect(0.58));
        assert!(st.has_app_patch());

        // 1. CLI --theme wins and suppresses desktop reload redraws (quiet cache).
        assert_eq!(st.active_theme_name(), "nord");
        assert_eq!(st.tokens().accent, ThemeTokens::nord().accent);
        assert_eq!(st.tokens().char_aspect, 0.58);
        assert!(!st.set_desktop_base(DesktopThemeBase::from_preset_name("dracula").unwrap()));
        assert_eq!(st.desktop_theme_name(), "dracula");
        assert_eq!(st.active_theme_name(), "nord");

        // 2. Clearing CLI override reveals FollowWithPatch over the quietly cached dracula base!
        assert!(st.set_cli_override(None));
        assert_eq!(st.active_theme_name(), "dracula");
        assert_eq!(st.tokens().bg_panel, ThemeTokens::dracula().bg_panel);
        assert_eq!(st.tokens().accent, green);
        assert_eq!(st.tokens().char_aspect, 0.58);

        // 3. Pinning a preset suppresses desktop base updates until returning to FollowDesktop.
        assert!(st.set_preference(ThemePreference::Preset {
            name: "warm".into(),
            patch: None,
        }));
        assert_eq!(st.active_theme_name(), "warm");
        assert!(!st.set_desktop_base(DesktopThemeBase::from_preset_name("kanagawa").unwrap()));
        assert_eq!(st.active_theme_name(), "warm");
        assert!(st.set_preference(ThemePreference::FollowDesktop));
        assert_eq!(st.active_theme_name(), "kanagawa");
        assert_eq!(st.tokens().char_aspect, 0.58);

        // 4. Cycling advances cleanly through THEME_PRESETS.
        let before = st.active_theme_name().to_owned();
        let after = st.cycle_preset().to_owned();
        assert_ne!(before, after);
        assert_eq!(st.tokens().char_aspect, 0.58);
    }

    #[test]
    fn cycle_preset_preserves_active_theme_patch() {
        let emerald = Color::rgb_hex(0x34d399, 1.0);
        let patch = ThemePatch::accent(emerald);

        // 1. Cycling from FollowWithPatch preserves the app's ThemePatch onto the next preset.
        let mut st = ThemeState::from_desktop_and_pref(
            DesktopThemeBase::builtin_dark(),
            ThemePreference::FollowWithPatch {
                patch: patch.clone(),
            },
        );
        assert_eq!(st.active_theme_name(), "dark");
        let next1 = st.cycle_preset().to_owned();
        assert_eq!(next1, THEME_PRESETS[1].name);
        assert_eq!(st.tokens().accent, emerald);
        assert_eq!(
            st.preference(),
            &ThemePreference::Preset {
                name: next1.clone(),
                patch: Some(patch.clone()),
            }
        );

        // 2. Cycling again from a patched Preset keeps preserving the ThemePatch.
        let next2 = st.cycle_preset().to_owned();
        assert_eq!(next2, THEME_PRESETS[2].name);
        assert_eq!(st.tokens().accent, emerald);
        assert_eq!(
            st.preference(),
            &ThemePreference::Preset {
                name: next2,
                patch: Some(patch),
            }
        );

        // 3. Cycling from FollowDesktop (no patch) keeps patch: None.
        let mut plain = ThemeState::from_desktop_and_pref(
            DesktopThemeBase::builtin_dark(),
            ThemePreference::FollowDesktop,
        );
        let plain_next = plain.cycle_preset().to_owned();
        assert_eq!(
            plain.preference(),
            &ThemePreference::Preset {
                name: plain_next,
                patch: None,
            }
        );
    }

    #[test]
    fn theme_preference_unknown_mode_falls_back_to_follow_desktop() {
        let parsed: ThemePreference =
            serde_json::from_str(r#"{"mode":"follow_system"}"#).expect("unknown mode decodes");
        assert_eq!(parsed, ThemePreference::FollowDesktop);

        let with_extra: ThemePreference =
            serde_json::from_str(r#"{"mode":"future_adaptive","extra":42}"#)
                .expect("unknown mode with extra keys decodes");
        assert_eq!(with_extra, ThemePreference::FollowDesktop);
    }
}
