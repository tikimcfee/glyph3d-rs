//! Foundation text, fold, trie, atlas, and float-texture modules.
//!
//! Host-side text metrics, the serial layout fold, codepoint trie, baked Slug
//! and colour-emoji atlas loaders, and float-texture table converters. The
//! wgpu upload types (`atlas::AtlasGpu`, `atlas::EmojiTexture`) are gated
//! behind the `wgpu` feature so `--no-default-features` stays wgpu-free.

use std::path::{Path, PathBuf};

pub mod atlas;
pub mod float_tables;
pub mod fold;
pub mod glyph_trie;
pub mod text;

pub use atlas::default_trie;

/// Compile-time repository `assets/` root (`<crate>/../../assets`).
pub fn repo_assets_dir() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../../assets")
}

/// Installed resource roots relative to `exe`:
/// - macOS `.app` bundle (`Contents/MacOS/<bin>` -> `Contents/Resources`)
/// - Unix/XDG prefix install (`<prefix>/bin/<bin>` -> `<prefix>/share/glyph3d`, with legacy
///   fallback to `<prefix>/share/glyph3d-wall` during the Stage transition)
fn installed_resource_dirs_for(exe: &Path) -> Vec<PathBuf> {
    let Some(bin_dir) = exe.parent() else {
        return Vec::new();
    };
    let Some(prefix) = bin_dir.parent() else {
        return Vec::new();
    };
    let mut dirs = Vec::with_capacity(3);
    if bin_dir.file_name().is_some_and(|n| n == "MacOS") {
        dirs.push(prefix.join("Resources"));
    }
    if bin_dir.file_name().is_some_and(|n| n == "bin") {
        dirs.push(prefix.join("share/glyph3d"));
        dirs.push(prefix.join("share/glyph3d-wall"));
    }
    dirs
}

/// Resolve a runtime asset in one place:
/// 1. `explicit` flag path (`--emoji-sheet PATH`), when given
/// 2. Bundle `Contents/Resources/<rel>` (macOS `.app`), `<prefix>/share/glyph3d/<rel>`, or
///    legacy `<prefix>/share/glyph3d-wall/<rel>` (Unix/XDG prefix install), when present on disk
/// 3. Repository checkout `<repo>/assets/<rel>`
pub fn resolve_runtime_asset(explicit: Option<&Path>, rel: &str) -> PathBuf {
    resolve_runtime_asset_with(
        explicit,
        std::env::current_exe().ok().as_deref(),
        &repo_assets_dir(),
        rel,
    )
}

/// Pure, testable core of [`resolve_runtime_asset`].
pub fn resolve_runtime_asset_with(
    explicit: Option<&Path>,
    current_exe: Option<&Path>,
    repo_assets: &Path,
    rel: &str,
) -> PathBuf {
    if let Some(path) = explicit {
        return path.to_path_buf();
    }
    if let Some(exe) = current_exe {
        for resources in installed_resource_dirs_for(exe) {
            let candidate = resources.join(rel);
            if candidate.exists() {
                return candidate;
            }
        }
    }
    repo_assets.join(rel)
}

pub fn atlas_dir() -> PathBuf {
    resolve_runtime_asset(None, "atlas/codepoints.bin")
        .parent()
        .expect("atlas/codepoints.bin has a parent directory")
        .to_path_buf()
}

/// Resolve the colour-emoji sheet path: explicit `--emoji-sheet` flag first,
/// then bundle `Contents/Resources/atlas/emoji-sheet.bin` (or Linux XDG share),
/// then the repository checkout's `assets/atlas/emoji-sheet.bin`.
pub fn resolve_emoji_sheet(explicit: Option<&Path>) -> PathBuf {
    resolve_runtime_asset(explicit, "atlas/emoji-sheet.bin")
}

pub fn default_emoji_sheet() -> PathBuf {
    resolve_emoji_sheet(None)
}

#[cfg(test)]
mod runtime_asset_tests {
    use super::*;

    #[test]
    fn share_glyph3d_preferred_over_legacy_glyph3d_wall_with_fallback() {
        let root = std::env::temp_dir().join(format!(
            "g3d-text-assets-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map_or(0, |d| d.as_nanos())
        ));
        let exe = root.join("local/bin/glyph3d-native");
        let missing_repo = root.join("no-repo-assets");
        let legacy = root.join("local/share/glyph3d-wall/atlas/emoji-sheet.bin");
        let neutral = root.join("local/share/glyph3d/atlas/emoji-sheet.bin");
        std::fs::create_dir_all(exe.parent().unwrap()).unwrap();
        std::fs::create_dir_all(legacy.parent().unwrap()).unwrap();
        std::fs::write(&legacy, b"legacy").unwrap();

        // 1. Legacy share/glyph3d-wall works when neutral share/glyph3d is absent.
        assert_eq!(
            resolve_runtime_asset_with(None, Some(&exe), &missing_repo, "atlas/emoji-sheet.bin"),
            legacy
        );

        // 2. Neutral share/glyph3d takes priority once present.
        std::fs::create_dir_all(neutral.parent().unwrap()).unwrap();
        std::fs::write(&neutral, b"neutral").unwrap();
        assert_eq!(
            resolve_runtime_asset_with(None, Some(&exe), &missing_repo, "atlas/emoji-sheet.bin"),
            neutral
        );

        // 3. Explicit path always overrides installed assets.
        let explicit = root.join("explicit.bin");
        assert_eq!(
            resolve_runtime_asset_with(
                Some(&explicit),
                Some(&exe),
                &missing_repo,
                "atlas/emoji-sheet.bin",
            ),
            explicit
        );

        let _ = std::fs::remove_dir_all(&root);
    }
}
