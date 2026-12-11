//! Font discovery for `glyph-compose` (no `wgpu`, no `wall-render`).
//!
//! The compositor draws text and terminals from one `glyph-font` [`FontAtlas`]. It prefers the
//! fonts bundled with the wall (`assets/fonts`, or the installed copy next to the binary) and,
//! when none are found, falls back to a monospace family installed on the system through
//! `glyph-font`'s own discovery (`resolve_family_spec`).

use std::path::{Path, PathBuf};

use glyph_font::{
    default_font_chain_lazy, resolve_family_spec, FontAtlas, FontError, MONASPACE_NEON_FAMILY,
};

use crate::batch::StageFont;

/// File whose presence marks a directory as holding the bundled fonts.
const MARKER: &str = "Cousine-Regular.ttf";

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

/// Candidate bundled font directories: installed resources next to the running binary
/// (`../Resources/fonts` in a macOS bundle, `../share/glyph3d-wall/fonts` in a prefix install),
/// then this repository's `assets/fonts`.
#[must_use]
pub fn bundled_font_dirs() -> Vec<PathBuf> {
    let mut dirs = Vec::new();
    if let Some(bin_dir) = std::env::current_exe()
        .ok()
        .and_then(|exe| exe.parent().map(Path::to_path_buf))
    {
        dirs.push(bin_dir.join("../Resources/fonts"));
        dirs.push(bin_dir.join("../share/glyph3d-wall/fonts"));
    }
    dirs.push(Path::new(env!("CARGO_MANIFEST_DIR")).join("../../assets/fonts"));
    dirs
}

/// The first bundled font directory that exists, if any.
#[must_use]
pub fn find_bundled_fonts_dir() -> Option<PathBuf> {
    bundled_font_dirs()
        .into_iter()
        .find(|d| d.join(MARKER).is_file())
}

/// Load the compositor's font: the bundled chain in `fonts_dir` (Monaspace Neon active,
/// like the wall), else a system monospace family.
///
/// # Errors
/// When neither the bundled chain nor any [`SYSTEM_MONOSPACE_FAMILIES`] entry loads.
pub fn load_stage_font(fonts_dir: Option<&Path>) -> Result<StageFont, FontError> {
    let bundled = fonts_dir
        .map(Path::to_path_buf)
        .filter(|d| d.join(MARKER).is_file())
        .or_else(find_bundled_fonts_dir);
    if let Some(dir) = bundled {
        let specs = default_font_chain_lazy(&dir, MONASPACE_NEON_FAMILY);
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
}
