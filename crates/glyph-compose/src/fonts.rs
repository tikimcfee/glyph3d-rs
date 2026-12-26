//! Font discovery for `glyph-compose` (no `wgpu`).
//!
//! The compositor draws text and terminals from one `glyph-font` [`glyph_font::FontAtlas`]
//! built via [`FontChainBuilder`], backed by bundled fonts (`assets/fonts`, or the installed copy
//! next to the binary), lazy bundled/OS script fallbacks, [`MissingGlyphPolicy::ReplacementChar`],
//! and [`SparseEmojiSource`] colour emoji.

use std::path::{Path, PathBuf};
use std::sync::Arc;

use glyph_font::{
    EmojiSource, FontChainBuilder, FontError, MissingGlyphPolicy,
    DEFAULT_SYSTEM_MONOSPACE_FAMILIES, MONASPACE_NEON_FAMILY,
};
use glyph_text::SparseEmojiSource;

use crate::batch::StageFont;

/// Default Stage optical weight (`wght` OpenType axis) for Monaspace Neon.
/// Tuned above 400 so strokes read with balanced optical presence alongside Stage's wider
/// reconstruction filter without altering `glyph-font`'s shared `native/` defaults.
pub const DEFAULT_STAGE_FONT_WEIGHT: f32 = 520.0;
/// Minimum accepted Stage variable-font optical weight (`MonaspaceNeonVar.ttf` floor).
pub const MIN_STAGE_FONT_WEIGHT: f32 = 200.0;
/// Maximum accepted Stage variable-font optical weight (`MonaspaceNeonVar.ttf` ceiling).
pub const MAX_STAGE_FONT_WEIGHT: f32 = 800.0;

/// Clamp a requested optical weight to Monaspace's valid `[200, 800]` range (falling back to
/// [`DEFAULT_STAGE_FONT_WEIGHT`] for non-finite inputs).
#[must_use]
pub fn clamp_stage_font_weight(weight: f32) -> f32 {
    if weight.is_finite() {
        weight.clamp(MIN_STAGE_FONT_WEIGHT, MAX_STAGE_FONT_WEIGHT)
    } else {
        DEFAULT_STAGE_FONT_WEIGHT
    }
}

/// File whose presence marks a directory as holding the bundled fonts.
const MARKER: &str = "Cousine-Regular.ttf";

/// Relative runtime asset path resolved via [`glyph_text::resolve_runtime_asset`].
const MARKER_ASSET: &str = "fonts/Cousine-Regular.ttf";

/// System monospace families tried, in order, when no bundled fonts are found.
pub const SYSTEM_MONOSPACE_FAMILIES: &[&str] = DEFAULT_SYSTEM_MONOSPACE_FAMILIES;

/// Candidate bundled font directories resolved via `glyph-text` (installed bundle/prefix
/// resources when present, plus this repository's `assets/fonts`).
#[must_use]
pub fn bundled_font_dirs() -> Vec<PathBuf> {
    let mut dirs = Vec::with_capacity(2);
    if let Some(resolved) = glyph_text::resolve_runtime_asset(None, MARKER_ASSET)
        .parent()
        .map(Path::to_path_buf)
    {
        dirs.push(resolved);
    }
    let repo_fonts = glyph_text::repo_assets_dir().join("fonts");
    if !dirs.contains(&repo_fonts) {
        dirs.push(repo_fonts);
    }
    dirs
}

/// The first bundled font directory that exists, if any.
#[must_use]
pub fn find_bundled_fonts_dir() -> Option<PathBuf> {
    let marker = glyph_text::resolve_runtime_asset(None, MARKER_ASSET);
    marker
        .is_file()
        .then(|| marker.parent().map(Path::to_path_buf))
        .flatten()
}

/// Load the compositor's font: the bundled chain in `fonts_dir` (Monaspace Neon active,
/// with Stage's default optical weight [`DEFAULT_STAGE_FONT_WEIGHT`], lazy OS script fallback,
/// `U+FFFD` replacement policy, and [`SparseEmojiSource`]), else a system monospace family.
///
/// # Errors
/// When neither the bundled chain nor any [`SYSTEM_MONOSPACE_FAMILIES`] entry loads.
pub fn load_stage_font(fonts_dir: Option<&Path>) -> Result<StageFont, FontError> {
    load_stage_font_with_weight(fonts_dir, DEFAULT_STAGE_FONT_WEIGHT)
}

/// Like [`load_stage_font`], overriding Monaspace Neon's variable-font `wght` axis to
/// `font_weight` (clamped to `200..=800`, with bold/bold-italic scaled proportionally up to 800)
/// without mutating `glyph-font`'s shared `native/` defaults.
///
/// # Errors
/// When neither the bundled chain nor any [`SYSTEM_MONOSPACE_FAMILIES`] entry loads.
pub fn load_stage_font_with_weight(
    fonts_dir: Option<&Path>,
    font_weight: f32,
) -> Result<StageFont, FontError> {
    let emoji_source = match SparseEmojiSource::open_default() {
        Ok(src) => Some(Arc::new(src)),
        Err(e) => {
            log::warn!(
                "glyph-compose: default emoji sheet unavailable ({e}); continuing without colour emoji"
            );
            None
        }
    };
    load_stage_font_with_weight_and_emoji(fonts_dir, font_weight, emoji_source)
}

/// Like [`load_stage_font_with_weight`], reusing a caller-supplied [`SparseEmojiSource`] (so live
/// weight reloads keep already-allocated sparse emoji indices and GPU texture layers in sync).
///
/// # Errors
/// When neither the bundled chain nor any [`SYSTEM_MONOSPACE_FAMILIES`] entry loads.
pub fn load_stage_font_with_weight_and_emoji(
    fonts_dir: Option<&Path>,
    font_weight: f32,
    emoji_source: Option<Arc<SparseEmojiSource>>,
) -> Result<StageFont, FontError> {
    load_stage_font_with_family_weight_and_emoji(fonts_dir, None, font_weight, emoji_source)
}

/// Like [`load_stage_font_with_weight_and_emoji`], applying `font_weight` to `primary_family`
/// (defaulting to [`MONASPACE_NEON_FAMILY`] when `None`) so live weight reloads honour whichever
/// variable family is currently active while preserving bundled siblings and `emoji_source`.
///
/// # Errors
/// When neither the bundled chain nor any [`SYSTEM_MONOSPACE_FAMILIES`] entry loads.
pub fn load_stage_font_with_family_weight_and_emoji(
    fonts_dir: Option<&Path>,
    primary_family: Option<&str>,
    font_weight: f32,
    emoji_source: Option<Arc<SparseEmojiSource>>,
) -> Result<StageFont, FontError> {
    let regular_wght = clamp_stage_font_weight(font_weight);
    let family_name = primary_family.unwrap_or(MONASPACE_NEON_FAMILY);
    let bundled = fonts_dir
        .map(Path::to_path_buf)
        .filter(|d| d.join(MARKER).is_file())
        .or_else(find_bundled_fonts_dir);
    let mut builder = FontChainBuilder::new()
        .optional_fonts_dir(bundled.as_deref().or(fonts_dir))
        .primary_family(family_name)
        .weight_override(Some(regular_wght))
        .include_bundled_siblings(true)
        .os_script_fallback(true)
        .missing_glyph_policy(MissingGlyphPolicy::ReplacementChar);
    if let Some(ref src) = emoji_source {
        builder = builder.emoji_source(Arc::clone(src) as Arc<dyn EmojiSource>);
    }
    let (atlas, family) = builder.build()?;
    Ok(StageFont::with_emoji_source(atlas, family, emoji_source))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// `glyph-ui` cannot load a font, so its default advance is a number: this holds it to
    /// the default family's real one, the one the compositor draws chrome text with.
    #[test]
    fn glyph_ui_measures_text_with_the_default_familys_advance() {
        let dir = find_bundled_fonts_dir().expect("repo assets/fonts");
        let font = load_stage_font(Some(&dir)).expect("bundled fonts load");
        assert!(
            (font.aspect - glyph_ui::DEFAULT_UI_CHAR_ASPECT).abs() < 1e-4,
            "Monaspace Neon advances {} em, glyph-ui assumes {}",
            font.aspect,
            glyph_ui::DEFAULT_UI_CHAR_ASPECT
        );
        assert_eq!(font.advance(20.0), 20.0 * font.aspect);
        let theme = glyph_ui::ThemeTokens::dark();
        assert!((theme.text_width("abcd", 20.0) - 4.0 * font.advance(20.0)).abs() < 1e-2);
    }

    #[test]
    fn repo_fonts_are_found_and_load() {
        let dir = find_bundled_fonts_dir().expect("repo assets/fonts");
        let mut font = load_stage_font(Some(&dir)).expect("bundled fonts load");
        assert!(
            font.aspect > 0.3 && font.aspect < 1.0,
            "aspect {}",
            font.aspect
        );
        let metrics = font.metrics();
        let mut slots = Vec::new();
        let n = crate::batch::push_text_unified(
            &mut font.atlas,
            &metrics,
            "Hi 3D",
            0.0,
            0.0,
            16.0,
            [1.0; 4],
            None,
            0.0,
            0,
            &mut slots,
            None,
        );
        assert_eq!(n, 4, "four inked glyphs, the space skipped");
        assert!(slots.iter().all(|g| g.glyph_id() != glyph_font::BLANK_SLOT));
        // Truncation drops what does not fit.
        let adv = font.advance(16.0);
        slots.clear();
        let n = crate::batch::push_text_unified(
            &mut font.atlas,
            &metrics,
            "abcdef",
            0.0,
            0.0,
            16.0,
            [1.0; 4],
            Some(adv * 3.0),
            0.0,
            0,
            &mut slots,
            None,
        );
        assert_eq!(n, 3);
    }

    #[test]
    fn stage_weight_override_changes_outlines_without_mutating_shared_native_chain() {
        let dir = find_bundled_fonts_dir().expect("repo assets/fonts");
        // Shared `glyph-font` default chain must remain untouched at wght=400 for `native/` goldens.
        let shared = glyph_font::default_font_chain(&dir);
        let neon = shared
            .iter()
            .find(|s| s.family.as_deref() == Some(MONASPACE_NEON_FAMILY))
            .expect("monaspace neon in shared chain");
        let wght = neon
            .variations
            .iter()
            .find(|v| v.tag == *b"wght")
            .expect("wght variation");
        assert_eq!(wght.value, 400.0);

        // Stage weight override produces genuinely distinct outlines for thin vs heavy weights.
        let mut light = load_stage_font_with_weight(Some(&dir), 300.0).expect("light loads");
        let mut heavy = load_stage_font_with_weight(Some(&dir), 700.0).expect("heavy loads");
        let s_light = light
            .atlas
            .glyph(light.family, glyph_font::Face::Regular, 'H');
        let s_heavy = heavy
            .atlas
            .glyph(heavy.family, glyph_font::Face::Regular, 'H');
        assert_ne!(s_light, glyph_font::BLANK_SLOT);
        assert_ne!(s_heavy, glyph_font::BLANK_SLOT);
        assert_ne!(
            light.atlas.curve_texture().data,
            heavy.atlas.curve_texture().data,
            "variable font wght=300 and wght=700 must yield distinct curve data"
        );
    }

    #[test]
    fn stage_font_family_is_cleanly_swappable_and_wires_emoji_source() {
        let dir = find_bundled_fonts_dir().expect("repo assets/fonts");
        let mut font = load_stage_font(Some(&dir)).expect("bundled fonts load");
        let emoji = font
            .emoji_source()
            .expect("default emoji sheet wired into StageFont");
        assert_eq!(
            emoji.allocated_count(),
            0,
            "SparseEmojiSource must decode zero PNGs at boot"
        );
        let orig_family = font.family;
        assert!(
            font.set_family_by_name("cousine"),
            "bundled sibling family 'cousine' must be registered and swappable"
        );
        assert_ne!(font.family, orig_family);
        assert_ne!(
            font.atlas
                .glyph(font.family, glyph_font::Face::Regular, 'H'),
            glyph_font::BLANK_SLOT
        );
        assert!(
            !font.set_family_by_name("nonexistent-font-family"),
            "unknown family swap must return false"
        );
        assert_ne!(font.family, orig_family);
        assert!(font.set_family_by_name(MONASPACE_NEON_FAMILY));
        assert_eq!(font.family, orig_family);
    }

    #[test]
    fn active_variable_family_weight_override_applies_to_non_default_family() {
        let dir = find_bundled_fonts_dir().expect("repo assets/fonts");
        let emoji = Arc::new(SparseEmojiSource::open_default().expect("open emoji sheet"));
        let mut light = load_stage_font_with_family_weight_and_emoji(
            Some(&dir),
            Some("monaspace-argon"),
            300.0,
            Some(Arc::clone(&emoji)),
        )
        .expect("light monaspace-argon loads");
        let mut heavy = load_stage_font_with_family_weight_and_emoji(
            Some(&dir),
            Some("monaspace-argon"),
            700.0,
            Some(Arc::clone(&emoji)),
        )
        .expect("heavy monaspace-argon loads");
        assert_eq!(light.atlas.family_id("monaspace-argon"), Some(light.family));
        assert_eq!(heavy.atlas.family_id("monaspace-argon"), Some(heavy.family));
        assert!(light.emoji_source().is_some() && heavy.emoji_source().is_some());
        let s_light = light
            .atlas
            .glyph(light.family, glyph_font::Face::Regular, 'H');
        let s_heavy = heavy
            .atlas
            .glyph(heavy.family, glyph_font::Face::Regular, 'H');
        assert_ne!(s_light, glyph_font::BLANK_SLOT);
        assert_ne!(s_heavy, glyph_font::BLANK_SLOT);
        assert_ne!(
            light.atlas.curve_texture().data,
            heavy.atlas.curve_texture().data,
            "monaspace-argon wght=300 and wght=700 must produce distinct outlines"
        );
    }
}
