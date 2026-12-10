//! Theme tokens: the few named colours, spaces and sizes every primitive is drawn in.
//!
//! The values live in config (`[wall.theme]` in `config/defaults.toml`, overridable and
//! reloaded live); this module only names them. Colours are `"#rrggbb"` or `"#rrggbbaa"`.

use serde::{Deserialize, Deserializer};

/// An sRGB colour with alpha, 8 bits a channel.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Rgba(pub [u8; 4]);

impl Rgba {
    /// Parse `#rrggbb` or `#rrggbbaa`.
    pub fn parse(text: &str) -> Result<Self, String> {
        let hex = text
            .strip_prefix('#')
            .ok_or_else(|| format!("colour '{text}' must start with #"))?;
        if !(hex.len() == 6 || hex.len() == 8) || !hex.bytes().all(|b| b.is_ascii_hexdigit()) {
            return Err(format!("colour '{text}' must be #rrggbb or #rrggbbaa"));
        }
        let byte = |i: usize| u8::from_str_radix(&hex[i..i + 2], 16).unwrap_or(0);
        let a = if hex.len() == 8 { byte(6) } else { 0xff };
        Ok(Self([byte(0), byte(2), byte(4), a]))
    }

    /// The same colour at `alpha` (0..=255).
    #[must_use]
    pub const fn with_alpha(self, alpha: u8) -> Self {
        Self([self.0[0], self.0[1], self.0[2], alpha])
    }
}

impl<'de> Deserialize<'de> for Rgba {
    fn deserialize<D: Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        let text = String::deserialize(d)?;
        Self::parse(&text).map_err(serde::de::Error::custom)
    }
}

/// Background levels, from the panel up: each step reads as "on top of" the last.
#[derive(Clone, Debug, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Surfaces {
    /// The activity bar and status bar.
    pub bar: Rgba,
    /// A side panel's body.
    pub panel: Rgba,
    /// A hovered row, a card, a field.
    pub raised: Rgba,
    /// A selected row, an active tab.
    pub selected: Rgba,
    /// What dims the canvas behind a modal.
    pub scrim: Rgba,
}

/// Lines between things.
#[derive(Clone, Debug, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Borders {
    pub subtle: Rgba,
    pub strong: Rgba,
    /// Keyboard focus.
    pub focus: Rgba,
}

/// Text in three tiers: what a row is, what it says about itself, and what can be skipped.
#[derive(Clone, Debug, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Texts {
    pub primary: Rgba,
    pub secondary: Rgba,
    pub muted: Rgba,
    /// Text on an accent fill.
    pub on_accent: Rgba,
}

/// The colours a [`crate::Tone`] stands for. Colour carries state only in dots and badges.
#[derive(Clone, Debug, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Tones {
    /// Working (an agent processing).
    pub info: Rgba,
    /// Needs a person (waiting on a prompt).
    pub warn: Rgba,
    pub error: Rgba,
    pub ok: Rgba,
    /// At rest.
    pub idle: Rgba,
}

/// The spacing scale, in logical pixels.
#[derive(Clone, Debug, PartialEq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Spacing {
    pub xs: f32,
    pub sm: f32,
    pub md: f32,
    pub lg: f32,
    pub xl: f32,
}

/// Corner radii, in logical pixels.
#[derive(Clone, Debug, PartialEq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Radii {
    pub sm: f32,
    pub md: f32,
    pub lg: f32,
}

/// Type sizes, in logical pixels. UI text is the sans; `mono` is for paths, ids and code.
#[derive(Clone, Debug, PartialEq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Fonts {
    pub body: f32,
    pub small: f32,
    pub title: f32,
    pub mono: f32,
}

/// Fixed sizes of the shell, in logical pixels.
#[derive(Clone, Debug, PartialEq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Sizes {
    /// A one-line row.
    pub row: f32,
    /// A row with a subtitle.
    pub row_two_line: f32,
    /// The activity bar's width, icons only.
    pub activity_bar: f32,
    /// Its width with each view's name beside its icon.
    pub activity_bar_wide: f32,
    /// The status bar's height.
    pub status_bar: f32,
    /// A side panel's width showing a list.
    pub panel: f32,
    /// A side panel's width showing a detail page.
    pub detail: f32,
}

/// Every token a primitive is drawn in.
#[derive(Clone, Debug, PartialEq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Theme {
    pub surface: Surfaces,
    pub border: Borders,
    pub text: Texts,
    pub accent: Rgba,
    pub tone: Tones,
    pub space: Spacing,
    pub radius: Radii,
    pub font: Fonts,
    pub size: Sizes,
}

impl Theme {
    /// The colour `tone` is drawn in.
    pub const fn tone(&self, tone: crate::Tone) -> Rgba {
        match tone {
            crate::Tone::Neutral => self.text.secondary,
            crate::Tone::Accent => self.accent,
            crate::Tone::Info => self.tone.info,
            crate::Tone::Warn => self.tone.warn,
            crate::Tone::Error => self.tone.error,
            crate::Tone::Ok => self.tone.ok,
            crate::Tone::Idle => self.tone.idle,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn colours_parse_with_and_without_alpha_and_refuse_the_rest() {
        assert_eq!(
            Rgba::parse("#1b2130").unwrap(),
            Rgba([0x1b, 0x21, 0x30, 0xff])
        );
        assert_eq!(
            Rgba::parse("#1b213080").unwrap(),
            Rgba([0x1b, 0x21, 0x30, 0x80])
        );
        assert!(Rgba::parse("1b2130").is_err());
        assert!(Rgba::parse("#1b21").is_err());
        assert!(Rgba::parse("#1b213g").is_err());
    }

    #[test]
    fn the_configured_theme_parses_and_names_every_token() {
        let text = include_str!("../../../config/defaults.toml");
        let doc: toml::Table = toml::from_str(text).expect("defaults.toml parses");
        let theme_table = doc["wall"]["theme"].clone();
        let theme: Theme = theme_table
            .try_into()
            .expect("[wall.theme] is a whole Theme");
        assert_eq!(theme.tone(crate::Tone::Accent), theme.accent);
        assert!(
            theme.size.detail > theme.size.panel,
            "a detail page is wider than a list"
        );
    }
}
