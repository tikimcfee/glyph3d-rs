//! Font discovery for `glyph-compose` (no `wgpu`).
//!
//! The compositor draws text and terminals from one `glyph-font` [`FontAtlas`]. It prefers the
//! bundled fonts (`assets/fonts`, or the installed copy next to the binary) and,
//! when none are found, falls back to a monospace family installed on the system through
//! `glyph-font`'s own discovery (`resolve_family_spec`).

use std::path::{Path, PathBuf};

use glyph_font::{
    default_font_chain_lazy, resolve_family_spec, FontAtlas, FontError, Variation,
    MONASPACE_NEON_FAMILY,
};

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

fn set_wght_variation(variations: &mut Vec<Variation>, wght: f32) {
    if let Some(v) = variations.iter_mut().find(|v| v.tag == *b"wght") {
        v.value = wght;
    } else {
        variations.push(Variation::new(*b"wght", wght));
    }
}

/// File whose presence marks a directory as holding the bundled fonts.
const MARKER: &str = "Cousine-Regular.ttf";

/// Relative runtime asset path resolved via [`glyph_text::resolve_runtime_asset`].
const MARKER_ASSET: &str = "fonts/Cousine-Regular.ttf";

/// System monospace families tried, in order, when no bundled fonts are found.
pub const SYSTEM_MONOSPACE_FAMILIES: &[&str] = &[
    "Monaspace Neon",
    "DejaVu Sans Mono",
    "Menlo",
    "SF Mono",
    "Liberation Mono",
    "Noto Sans Mono",
    "Cousine",
];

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
/// with Stage's default optical weight [`DEFAULT_STAGE_FONT_WEIGHT`]), else a system monospace
/// family.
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
    let regular_wght = clamp_stage_font_weight(font_weight);
    let bold_wght = (regular_wght + 300.0).min(MAX_STAGE_FONT_WEIGHT);
    let bundled = fonts_dir
        .map(Path::to_path_buf)
        .filter(|d| d.join(MARKER).is_file())
        .or_else(find_bundled_fonts_dir);
    if let Some(dir) = bundled {
        let mut specs = default_font_chain_lazy(&dir, MONASPACE_NEON_FAMILY);
        for spec in &mut specs {
            if spec.family.as_deref() == Some(MONASPACE_NEON_FAMILY) {
                set_wght_variation(&mut spec.variations, regular_wght);
                if let Some(italic) = spec.italic.as_mut() {
                    set_wght_variation(&mut italic.variations, regular_wght);
                }
                if let Some(bold) = spec.bold.as_mut() {
                    set_wght_variation(&mut bold.variations, bold_wght);
                }
                if let Some(bold_italic) = spec.bold_italic.as_mut() {
                    set_wght_variation(&mut bold_italic.variations, bold_wght);
                }
            }
        }
        match FontAtlas::load(&specs) {
            Ok(atlas) => {
                let family = atlas
                    .family_id(MONASPACE_NEON_FAMILY)
                    .unwrap_or_else(|| atlas.default_family());
                return Ok(StageFont::new(atlas, family));
            }
            Err(e) => log::warn!(
                "glyph-compose: bundled fonts in {} failed to load ({e}); trying system fonts",
                dir.display()
            ),
        }
    }
    let probe_dir = fonts_dir.map_or_else(|| PathBuf::from("."), Path::to_path_buf);
    let mut last_err = None;
    for name in SYSTEM_MONOSPACE_FAMILIES {
        let loaded = resolve_family_spec(&probe_dir, name)
            .and_then(|spec| FontAtlas::load(std::slice::from_ref(&spec)));
        match loaded {
            Ok(atlas) => {
                log::info!("glyph-compose: using system font family {name}");
                let family = atlas.default_family();
                return Ok(StageFont::new(atlas, family));
            }
            Err(e) => last_err = Some(e),
        }
    }
    Err(last_err.unwrap_or_else(|| FontError::FamilyNotFound("monospace".to_owned())))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn repo_fonts_are_found_and_load() {
        let dir = find_bundled_fonts_dir().expect("repo assets/fonts");
        let mut font = load_stage_font(Some(&dir)).expect("bundled fonts load");
        assert!(
            font.aspect > 0.3 && font.aspect < 1.0,
            "aspect {}",
            font.aspect
        );
        let mut out = Vec::new();
        let n = font.push_text("Hi 3D", 0.0, 0.0, 16.0, [1.0; 4], None, 0.0, &mut out);
        assert_eq!(n, 4, "four inked glyphs, the space skipped");
        assert!(out.iter().all(|g| g.slot != glyph_font::BLANK_SLOT));
        // Truncation drops what does not fit.
        let adv = font.advance(16.0);
        out.clear();
        let n = font.push_text(
            "abcdef",
            0.0,
            0.0,
            16.0,
            [1.0; 4],
            Some(adv * 3.0),
            0.0,
            &mut out,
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
}
