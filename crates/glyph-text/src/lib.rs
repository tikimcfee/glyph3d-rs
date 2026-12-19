//! Foundation text, fold, trie, runtime snapshot, sparse emoji, shared GPU atlas,
//! and float-texture modules.
//!
//! Host-side text metrics, the serial layout fold, codepoint trie, lock-free
//! [`TrieSnapshot`], lazy [`SparseEmojiSource`], and float-texture table converters.
//! The wgpu upload types ([`SharedGlyphAtlas`], [`SparseEmojiTexture`]) are gated
//! behind the `wgpu` feature so `--no-default-features` stays wgpu-free.

use std::path::{Path, PathBuf};

pub mod atlas;
pub mod float_tables;
pub mod fold;
pub mod glyph_trie;
#[cfg(feature = "wgpu")]
pub mod shared_atlas;
pub mod sparse_emoji;
pub mod text;
pub mod trie_snapshot;

pub use atlas::default_trie;
#[cfg(feature = "wgpu")]
pub use shared_atlas::SharedGlyphAtlas;
#[cfg(feature = "wgpu")]
pub use sparse_emoji::SparseEmojiTexture;
pub use sparse_emoji::{
    EmojiAtlasParams, EmojiMipLevel, PendingEmojiCell, SparseEmojiGrid, SparseEmojiSource,
    SPARSE_EMOJI_COLS, SPARSE_EMOJI_INIT_ROWS, SPARSE_EMOJI_MAX_ROWS,
};
pub use trie_snapshot::{
    slot_ink_table, LayoutTrie, MissKey, ResolvedScalar, ResolvedSequence, SeqLookup, TrieSnapshot,
    FLAG_UNRESOLVED,
};

/// Compile-time repository `assets/` root (`<crate>/../../assets`).
pub fn repo_assets_dir() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../../assets")
}

/// Installed resource roots relative to `exe`:
/// - macOS `.app` bundle (`Contents/MacOS/<bin>` -> `Contents/Resources`)
/// - Unix/XDG prefix install (`<prefix>/bin/<bin>` -> `<prefix>/share/glyph3d`)
fn installed_resource_dirs_for(exe: &Path) -> Vec<PathBuf> {
    let Some(bin_dir) = exe.parent() else {
        return Vec::new();
    };
    let Some(prefix) = bin_dir.parent() else {
        return Vec::new();
    };
    let mut dirs = Vec::with_capacity(2);
    if bin_dir.file_name().is_some_and(|n| n == "MacOS") {
        dirs.push(prefix.join("Resources"));
    }
    if bin_dir.file_name().is_some_and(|n| n == "bin") {
        dirs.push(prefix.join("share/glyph3d"));
    }
    dirs
}

/// Resolve a runtime asset in one place:
/// 1. `explicit` flag path (`--emoji-sheet PATH`), when given
/// 2. Bundle `Contents/Resources/<rel>` (macOS `.app`) or `<prefix>/share/glyph3d/<rel>`
///    (Unix/XDG prefix install), when present on disk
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
