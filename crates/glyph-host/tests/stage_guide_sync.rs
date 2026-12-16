//! Automated drift checks keeping `docs/stage-guide.md` synchronized with live Rust
//! keybinding (`KeybindAction::ALL`), setting (`SETTINGS`), and `stagectl` (`STAGECTL_VERBS`)
//! definitions.
//!
//! Run `UPDATE_STAGE_GUIDE=1 cargo test -p glyph-host` to regenerate out-of-sync fenced blocks.

use std::path::PathBuf;

use glyph_host::{render_stage_keybinds_table, render_stage_settings_table, sync_guide_block};
use glyph_port::render_stagectl_verbs_markdown;

fn guide_path() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("..")
        .join("..")
        .join("docs")
        .join("stage-guide.md")
}

#[test]
fn stage_guide_keybinds_settings_and_stagectl_blocks_stay_in_sync() {
    let path = guide_path();
    sync_guide_block(&path, "stage-keybinds", &render_stage_keybinds_table())
        .expect("docs/stage-guide.md stage-keybinds block drifted");
    sync_guide_block(&path, "stage-settings", &render_stage_settings_table())
        .expect("docs/stage-guide.md stage-settings block drifted");
    sync_guide_block(&path, "stagectl-verbs", &render_stagectl_verbs_markdown())
        .expect("docs/stage-guide.md stagectl-verbs block drifted");
}

#[test]
fn stage_guide_contains_all_expected_sections() {
    let content = std::fs::read_to_string(guide_path()).expect("read docs/stage-guide.md");
    let headings: Vec<&str> = content
        .lines()
        .filter_map(|line| line.strip_prefix("## "))
        .collect();
    assert_eq!(
        headings,
        vec![
            "Overview & Groups",
            "Getting Started & Files",
            "Windows, Splits & Apps",
            "Camera & Views",
            "Hide vs Permanent Kill",
            "Dock, Minimap & Settings",
            "CLI, Agents & Tour",
            "Companion: TinyTab",
            "CLI Flags Reference",
            "Keybindings Reference",
            "Settings Reference",
            "stagectl Reference",
        ],
        "top-level ## sections in docs/stage-guide.md changed unexpectedly"
    );
}
