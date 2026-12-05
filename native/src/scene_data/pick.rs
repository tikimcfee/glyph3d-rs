//! Plain picking records shared by repo, text_scene, scene, cli and
//! `glyph_scene::pick`.

use std::path::PathBuf;

use crate::layout::types::ItemParams;

/// Per-view pick record (`PickContext::files[view]`): everything needed to
/// (a) hit-test the file's AABB under its group's LIVE TRS and (b) re-derive
/// its glyph geometry via a deterministic engine re-run
/// (`repo::rederive_cached` with `item`). The view's group row and slot
/// range are the view registry's (`GlyphScene::views`), not copied here.
pub struct PickFileInfo {
    pub rel_path: String,
    /// The exact engine params this file was laid out with.
    pub item: ItemParams,
    /// Local-space (pre-TRS) 3D AABB, same margins as the cull segment.
    pub aabb_min: [f32; 3],
    pub aabb_max: [f32; 3],
}

/// Repo-mode pick context (one per staged scene).
pub struct PickContext {
    pub root: PathBuf,
    /// One record per view, indexed by view.
    pub files: Vec<PickFileInfo>,
    pub content: Option<std::collections::HashMap<String, std::sync::Arc<Vec<u8>>>>,
    pub folds: std::collections::HashMap<String, Vec<std::ops::Range<u32>>>,
}

/// A pick request — scripted (CLI) or interactive (click).
#[derive(Clone, Debug)]
pub enum PickCommand {
    /// Group-level pick: first file whose rel path contains the substring.
    File(String),
    /// Group-level pick: the first view drawn with this group row.
    Group(u32),
    /// Deterministic glyph pick: exact folded (row, col) within that file.
    RowCol { file: String, row: u32, col: u32 },
    /// Ray pick through a physical pixel of the current viewport.
    Pixel { x: f32, y: f32 },
    /// Clear the active selection.
    Clear,
}

/// A resolved glyph within a file.
#[derive(Clone)]
pub struct PickGlyph {
    /// Record index within the file (== UTF-8 leader index).
    pub record: usize,
    /// Arena slot (global), None for blank/missing records (no instance).
    pub slot: Option<u32>,
    pub row: u32,
    pub col: u32,
    /// Source line (0-based) — differs from `row` under wrap/pagination.
    pub line: u32,
    pub byte_off: usize,
    pub ch: char,
    /// Local (pre-TRS) layout position/metrics — the verb write-back basis.
    pub pos: [f32; 3],
    pub advance: f32,
    pub height: f32,
}

/// A resolved pick: always the file's view; the glyph when one is close
/// enough. The view's group row, slots and segment are asked of the view
/// registry when a verb needs them.
#[derive(Clone)]
pub struct PickHit {
    pub view: u32,
    pub rel_path: String,
    pub glyph: Option<PickGlyph>,
}
