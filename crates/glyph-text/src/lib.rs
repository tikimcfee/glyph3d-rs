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
pub mod png_io;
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

/// The checkout this binary can read its own tree from, when it has one. Every runtime use of
/// "the repository this was built from" asks here, so a path into a build machine is compiled
/// into no binary that leaves it.
///
/// - A build made in a checkout (every profile but a `cargo glyph dist` build, and every
///   test): the tree it was compiled in, `<this crate>/../..`.
/// - A `cargo glyph dist` build (`--cfg glyph_dist`): no path is compiled in. An install made
///   from a checkout names it in the `tree` line of the `BUILD` stamp beside its resources
///   (`cargo glyph install` writes it), and that line is the answer; a binary still where
///   cargo put it, `<checkout>/target/<profile>/`, belongs to that checkout. A portable
///   release is neither, so there is no checkout and this is `None`.
pub fn checkout_root() -> Option<PathBuf> {
    #[cfg(not(glyph_dist))]
    {
        Some(Path::new(env!("CARGO_MANIFEST_DIR")).join("../.."))
    }
    #[cfg(glyph_dist)]
    {
        let exe = std::env::current_exe().ok()?;
        installed_checkout_root(&exe).or_else(|| in_place_checkout_root(&exe))
    }
}

/// The checkout an `exe` still sitting where cargo built it belongs to:
/// `<checkout>/target/<profile>/<exe>`.
#[cfg(any(glyph_dist, test))]
fn in_place_checkout_root(exe: &Path) -> Option<PathBuf> {
    let target = exe.parent()?.parent()?;
    let checkout = target.parent()?;
    (target.file_name()? == "target" && checkout.join("Cargo.toml").is_file())
        .then(|| checkout.to_path_buf())
}

/// The checkout an installed `exe` was built from: the `tree` line of the `BUILD` stamp in its
/// resource directory, when that directory is still there.
#[cfg(any(glyph_dist, test))]
fn installed_checkout_root(exe: &Path) -> Option<PathBuf> {
    installed_resource_dirs_for(exe)
        .into_iter()
        .filter_map(|dir| std::fs::read_to_string(dir.join("BUILD")).ok())
        .filter_map(|stamp| tree_of_build_stamp(&stamp))
        .find(|tree| tree.is_dir())
}

/// The absolute path a `BUILD` stamp's `tree <path>` line names, if it has one.
#[cfg(any(glyph_dist, test))]
fn tree_of_build_stamp(stamp: &str) -> Option<PathBuf> {
    stamp
        .lines()
        .filter_map(|line| line.strip_prefix("tree "))
        .map(|path| PathBuf::from(path.trim()))
        .find(|path| path.is_absolute())
}

/// The checkout's `assets/` directory ([`checkout_root`]). In a build that has no checkout it
/// is `assets` beside the executable, which a release does not have: what matters is that the
/// path does not depend on the working directory, so a Stage started inside some other tree
/// reads nothing from it.
pub fn repo_assets_dir() -> PathBuf {
    checkout_root().map_or_else(
        || assets_beside(std::env::current_exe().ok().as_deref()),
        |root| root.join("assets"),
    )
}

/// `assets` in the directory of `exe`; a bare `assets` only when the OS cannot name the
/// executable.
fn assets_beside(exe: Option<&Path>) -> PathBuf {
    exe.and_then(Path::parent)
        .map_or_else(|| PathBuf::from("assets"), |dir| dir.join("assets"))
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

#[cfg(test)]
mod tests {
    use super::*;

    /// A scratch directory of this test's own, emptied first.
    fn scratch(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "glyph-text-checkout-root-{name}-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn a_build_stamp_names_its_tree_only_with_an_absolute_tree_line() {
        assert_eq!(
            tree_of_build_stamp("c0ffee1 main 2026-12-21 08:40\ntree /srv/checkout\nprofile dist"),
            Some(PathBuf::from("/srv/checkout"))
        );
        // A portable stamp has no `tree` line: no checkout.
        assert_eq!(
            tree_of_build_stamp("version 0.1.0\ncommit c0ffee1\nprofile dist\ntermd 1.15\n"),
            None
        );
        // A relative or empty path is not a checkout this binary can find again.
        assert_eq!(tree_of_build_stamp("tree checkout\nprofile dist"), None);
        assert_eq!(tree_of_build_stamp("tree \nprofile dist"), None);
        // `tree` must be the line's own key, not a word inside another line.
        assert_eq!(tree_of_build_stamp("profile tree /srv/checkout"), None);
    }

    #[test]
    fn an_install_finds_its_checkout_through_the_stamp_beside_its_resources() {
        let root = scratch("install");
        let checkout = root.join("checkout");
        std::fs::create_dir_all(&checkout).unwrap();
        let stamp = format!("c0ffee1 main\ntree {}\nprofile dist\n", checkout.display());

        // A Unix prefix install: <prefix>/bin/<exe> beside <prefix>/share/glyph3d/BUILD.
        let exe = root.join("prefix/bin/glyph3d-stage");
        let share = root.join("prefix/share/glyph3d");
        std::fs::create_dir_all(&share).unwrap();
        std::fs::write(share.join("BUILD"), &stamp).unwrap();
        assert_eq!(installed_checkout_root(&exe), Some(checkout.clone()));

        // A macOS bundle: Contents/MacOS/<exe> beside Contents/Resources/BUILD.
        let app_exe = root.join("Stage.app/Contents/MacOS/glyph3d-stage");
        let resources = root.join("Stage.app/Contents/Resources");
        std::fs::create_dir_all(&resources).unwrap();
        std::fs::write(resources.join("BUILD"), &stamp).unwrap();
        assert_eq!(installed_checkout_root(&app_exe), Some(checkout.clone()));

        // The checkout the stamp names is gone: there is none to read.
        std::fs::remove_dir_all(&checkout).unwrap();
        assert_eq!(installed_checkout_root(&exe), None);

        // A portable stamp, and an executable outside any install layout: none either.
        std::fs::write(share.join("BUILD"), "version 0.1.0\nprofile dist\n").unwrap();
        assert_eq!(installed_checkout_root(&exe), None);
        assert_eq!(
            installed_checkout_root(&root.join("loose/glyph3d-stage")),
            None
        );

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn a_binary_where_cargo_built_it_belongs_to_that_checkout() {
        let root = scratch("in-place");
        let checkout = root.join("checkout");
        std::fs::create_dir_all(checkout.join("target/dist")).unwrap();
        let exe = checkout.join("target/dist/glyph3d-stage");
        // No manifest above `target/`: this is not a checkout.
        assert_eq!(in_place_checkout_root(&exe), None);
        std::fs::write(checkout.join("Cargo.toml"), "[workspace]\n").unwrap();
        assert_eq!(in_place_checkout_root(&exe), Some(checkout.clone()));
        // Only `<checkout>/target/<profile>/<exe>`: not one level deeper, and not a directory
        // of another name beside a manifest.
        assert_eq!(
            in_place_checkout_root(&checkout.join("target/dist/deps/glyph3d-stage")),
            None
        );
        std::fs::create_dir_all(checkout.join("bin/dist")).unwrap();
        assert_eq!(
            in_place_checkout_root(&checkout.join("bin/dist/glyph3d-stage")),
            None
        );
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn without_a_checkout_assets_are_sought_beside_the_executable() {
        assert_eq!(
            assets_beside(Some(Path::new("/opt/stage/bin/glyph3d-stage"))),
            PathBuf::from("/opt/stage/bin/assets")
        );
        assert!(assets_beside(Some(Path::new("/opt/stage/bin/glyph3d-stage"))).is_absolute());
        assert_eq!(assets_beside(None), PathBuf::from("assets"));
    }

    #[cfg(not(glyph_dist))]
    #[test]
    fn a_checkout_build_reads_this_repository() {
        let root = checkout_root().expect("a test build is made in its checkout");
        assert!(root.join("crates/glyph-text/Cargo.toml").is_file());
        assert_eq!(repo_assets_dir(), root.join("assets"));
    }
}
