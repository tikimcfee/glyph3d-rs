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
}
