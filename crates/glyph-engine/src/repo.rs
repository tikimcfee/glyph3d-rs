//! Stage E2 — repository-scale loading.
//!
//! Walks a repository (source-extension whitelist; VCS/build/dependency dirs
//! skipped), lays every file out through the layout seam (`HyperLayout`,
//! whatever `--repo-engine` says), and fills ONE
//! glyph arena. The backend writes instances straight into the arena.
//! Each file is one VIEW (`glyph_scene_data::views`: its
//! item row is the file's index) drawn with its own GROUP row, placed on a
//! 2D grid of code pages; files are views {slot range, engine params} into
//! the shared arena — the web's MegaGlyphField architecture (one arena,
//! files as views). The group row is the file's index too, except under the
//! registry's witness (`group_rows_of_views`); nothing downstream assumes it.
//!
//! Correctness guards:
//! - only valid UTF-8 files reach the layout (valid UTF-8 cannot decode a
//!   codepoint past the trie's 4352-entry block index — the decode assumes
//!   well-formed leads);
//! - the 10 MB per-file cap also keeps every item far under 2^24 bytes, the
//!   point past which a per-item ordinal carried in an f32 would alias
//!   (`schema/glyph-identity.json` states the rule).

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

use crate::atlas::EngineAtlas;
use crate::text_scene::StagedText;
use glyph_font::{EmojiSheetIndex, Face, FamilyId, FontAtlas};
use glyph_layout::layout::{GlyphArena, ItemParams, LayoutItem, Paint};
use glyph_scene_data::{GlyphInstance, GroupRow};
use glyph_text::TrieSnapshot;

use glyph_layout::repo::{
    build_file_blocks, compact_folds, extension_tint, file_item_params, line_of_byte,
    line_starts_of, place_views, rederive_cached, tile_views_with_metrics, walk_repo,
    walk_repo_with_limits, FileView, LoadStats, PrefetchedRepo, RepoParams, RepoWalkError,
    RepoWalkLimits, Strategy, WalkResult, MAX_FILE_BYTES,
};
use glyph_scene_data::layout_types::RepoFile;

pub struct RepoLoad {
    pub arena: GlyphArena,
    pub groups: Vec<GroupRow>,
    pub files: Vec<FileView>,
    pub bounds_min: [f32; 3],
    pub bounds_max: [f32; 3],
    pub stats: LoadStats,
    /// Whether the load painted every glyph one flat colour — every load
    /// since the syntax heuristic's retirement (2026-10-11). A flat load's
    /// far-LOD backdrop takes its file's extension tint; a load that painted
    /// per-glyph colours (spans, at load) would fold them from its slots.
    pub painted_flat: bool,
    /// Stage G: repo root — the pick path re-reads/re-runs individual files
    /// from it.
    pub root: PathBuf,
    /// Hierarchical layout controller and spatial scene graph.
    pub controller: Option<crate::layout_stack::LayoutController>,
    /// Lock-free `TrieSnapshot` populated during layout (carries live primary
    /// metrics and every resolved scalar/sequence for picking & re-derivation).
    pub trie: Arc<TrieSnapshot>,
}

/// Walk `dir` and compute per-file `ItemParams` without running the legacy
/// baked `TrieTable` Pass 1 (used by background walk prefetch threads before
/// `HyperLayout::run_with_atlas` executes its 2-phase live Pass 1).
pub fn walk_only_prefetched(dir: &Path, params: RepoParams) -> PrefetchedRepo {
    let walk = walk_repo(dir);
    let file_params: Vec<ItemParams> = walk
        .files
        .iter()
        .map(|f| file_item_params(&params, f.bytes.len(), f.newline_count))
        .collect();
    PrefetchedRepo {
        walk,
        file_params,
        hyper_data: None,
    }
}

/// Single-pass bounded counterpart to [`walk_only_prefetched`]: enforces [`RepoWalkLimits`]
/// during directory discovery before reading file contents, then reads and validates UTF-8
/// files in parallel and builds per-file `ItemParams`.
pub fn walk_only_prefetched_with_limits(
    dir: &Path,
    params: RepoParams,
    limits: RepoWalkLimits,
) -> Result<PrefetchedRepo, RepoWalkError> {
    let walk = walk_repo_with_limits(dir, limits)?;
    let file_params: Vec<ItemParams> = walk
        .files
        .iter()
        .map(|f| file_item_params(&params, f.bytes.len(), f.newline_count))
        .collect();
    Ok(PrefetchedRepo {
        walk,
        file_params,
        hyper_data: None,
    })
}

/// Whole-repo load: walk → paint → the layout seam → grid layout.
///
/// `strategy` selects how `HyperLayout` runs (`Hyper` alone gets the
/// background prefetch).
pub fn load_repo(root: &Path, params: &RepoParams, strategy: Strategy) -> RepoLoad {
    let mut atlas = EngineAtlas::open_default();
    let emoji = atlas.emoji_source.clone();
    load_repo_from_walk_with_atlas(
        root,
        walk_repo(root),
        params,
        strategy,
        None,
        GlyphArena::new(),
        None,
        &mut atlas.font_atlas,
        atlas.family,
        emoji.as_deref().map(|s| s.index()),
    )
}

/// Single-pass bounded counterpart to [`load_repo`]: enforces [`RepoWalkLimits`] during
/// discovery and returns `Err` instead of panicking on limit refusal or budget failure.
pub fn try_load_repo_with_limits(
    root: &Path,
    params: &RepoParams,
    strategy: Strategy,
    limits: RepoWalkLimits,
) -> Result<RepoLoad, String> {
    let prefetched =
        walk_only_prefetched_with_limits(root, *params, limits).map_err(|e| e.to_string())?;
    try_load_repo_from_prefetched(
        root,
        prefetched,
        params,
        strategy,
        None,
        GlyphArena::new(),
        None,
    )
}

/// The loader proper — everything past the walk. Split so the SAME pipeline
/// serves disk walks (`load_repo`) and caller-owned content
/// (`WalkResult::from_files`, the P1-live envelope path): the fold is a pure
/// function of (bytes, params) either way, and only the bytes' provenance
/// differs.
pub fn load_items(
    walk: WalkResult,
    walk_dur: Duration,
    root: &Path,
    params: &RepoParams,
    strategy: Strategy,
    folds: Option<&std::collections::HashMap<String, Vec<std::ops::Range<u32>>>>,
) -> RepoLoad {
    let mut atlas = EngineAtlas::open_default();
    let emoji = atlas.emoji_source.clone();
    load_items_with_atlas(
        walk,
        walk_dur,
        root,
        params,
        strategy,
        folds,
        &mut atlas.font_atlas,
        atlas.family,
        emoji.as_deref().map(|s| s.index()),
    )
}

/// [`load_items`] resolving glyphs into a caller-owned live [`FontAtlas`].
#[expect(
    clippy::too_many_arguments,
    reason = "caller-owned walk, params, folds, and live FontAtlas/family/emoji index"
)]
pub fn load_items_with_atlas(
    walk: WalkResult,
    _walk_dur: Duration,
    root: &Path,
    params: &RepoParams,
    strategy: Strategy,
    folds: Option<&std::collections::HashMap<String, Vec<std::ops::Range<u32>>>>,
    font_atlas: &mut FontAtlas,
    family: FamilyId,
    emoji_index: Option<&EmojiSheetIndex>,
) -> RepoLoad {
    load_repo_from_walk_with_atlas(
        root,
        walk,
        params,
        strategy,
        None,
        GlyphArena::new(),
        folds,
        font_atlas,
        family,
        emoji_index,
    )
}

/// `load_repo` with the walk and the arena already in hand.
pub fn load_repo_from_walk(
    root: &Path,
    walk: WalkResult,
    params: &RepoParams,
    strategy: Strategy,
    home: Option<&glyph_gpu::budget::SlotHome>,
    arena: GlyphArena,
    folds: Option<&std::collections::HashMap<String, Vec<std::ops::Range<u32>>>>,
) -> RepoLoad {
    let mut atlas = EngineAtlas::open_default();
    let emoji = atlas.emoji_source.clone();
    load_repo_from_walk_with_atlas(
        root,
        walk,
        params,
        strategy,
        home,
        arena,
        folds,
        &mut atlas.font_atlas,
        atlas.family,
        emoji.as_deref().map(|s| s.index()),
    )
}

/// [`load_repo_from_walk`] resolving glyphs into a caller-owned live [`FontAtlas`].
#[expect(
    clippy::too_many_arguments,
    reason = "walk, layout params, optional SlotHome, arena, folds, and live FontAtlas inputs"
)]
pub fn load_repo_from_walk_with_atlas(
    root: &Path,
    walk: WalkResult,
    params: &RepoParams,
    strategy: Strategy,
    home: Option<&glyph_gpu::budget::SlotHome>,
    arena: GlyphArena,
    folds: Option<&std::collections::HashMap<String, Vec<std::ops::Range<u32>>>>,
    font_atlas: &mut FontAtlas,
    family: FamilyId,
    emoji_index: Option<&EmojiSheetIndex>,
) -> RepoLoad {
    let file_params: Vec<ItemParams> = walk
        .files
        .iter()
        .map(|f| file_item_params(params, f.bytes.len(), f.newline_count))
        .collect();

    let prefetched = PrefetchedRepo {
        walk,
        file_params,
        hyper_data: None,
    };

    load_repo_from_prefetched_with_atlas(
        root,
        prefetched,
        params,
        strategy,
        home,
        arena,
        folds,
        font_atlas,
        family,
        emoji_index,
    )
}

/// Fallible counterpart to [`load_repo_from_prefetched`]: propagates memory-budget
/// refusals and layout errors as `Err` instead of panicking (used by Stage's `+Repo`
/// host path so an oversized directory can never bring down the compositor).
pub fn try_load_repo_from_prefetched(
    root: &Path,
    prefetched: PrefetchedRepo,
    params: &RepoParams,
    strategy: Strategy,
    home: Option<&glyph_gpu::budget::SlotHome>,
    arena: GlyphArena,
    folds: Option<&std::collections::HashMap<String, Vec<std::ops::Range<u32>>>>,
) -> Result<RepoLoad, String> {
    let mut atlas = EngineAtlas::open(None)?;
    let emoji = atlas.emoji_source.clone();
    try_load_repo_from_prefetched_with_atlas(
        root,
        prefetched,
        params,
        strategy,
        home,
        arena,
        folds,
        &mut atlas.font_atlas,
        atlas.family,
        emoji.as_deref().map(|s| s.index()),
    )
}

/// [`try_load_repo_from_prefetched`] resolving glyphs into a caller-owned live [`FontAtlas`].
#[expect(
    clippy::too_many_arguments,
    reason = "prefetched walk, params, SlotHome, arena, folds, and live FontAtlas inputs"
)]
pub fn try_load_repo_from_prefetched_with_atlas(
    root: &Path,
    prefetched: PrefetchedRepo,
    params: &RepoParams,
    strategy: Strategy,
    home: Option<&glyph_gpu::budget::SlotHome>,
    arena: GlyphArena,
    folds: Option<&std::collections::HashMap<String, Vec<std::ops::Range<u32>>>>,
    font_atlas: &mut FontAtlas,
    family: FamilyId,
    emoji_index: Option<&EmojiSheetIndex>,
) -> Result<RepoLoad, String> {
    let plan = ViewPlan {
        buffer_of_view: (0..prefetched.walk.files.len() as u32).collect(),
        placement: Placement::Controller,
    };
    try_load_views_with_atlas(
        root,
        prefetched,
        plan,
        params,
        strategy,
        home,
        arena,
        folds,
        font_atlas,
        family,
        emoji_index,
    )
}

pub fn load_repo_from_prefetched(
    root: &Path,
    prefetched: PrefetchedRepo,
    params: &RepoParams,
    strategy: Strategy,
    home: Option<&glyph_gpu::budget::SlotHome>,
    arena: GlyphArena,
    folds: Option<&std::collections::HashMap<String, Vec<std::ops::Range<u32>>>>,
) -> RepoLoad {
    try_load_repo_from_prefetched(root, prefetched, params, strategy, home, arena, folds)
        .unwrap_or_else(|e| panic!("{e}"))
}

/// [`load_repo_from_prefetched`] resolving glyphs into a caller-owned live [`FontAtlas`].
#[expect(
    clippy::too_many_arguments,
    reason = "prefetched walk, params, SlotHome, arena, folds, and live FontAtlas inputs"
)]
pub fn load_repo_from_prefetched_with_atlas(
    root: &Path,
    prefetched: PrefetchedRepo,
    params: &RepoParams,
    strategy: Strategy,
    home: Option<&glyph_gpu::budget::SlotHome>,
    arena: GlyphArena,
    folds: Option<&std::collections::HashMap<String, Vec<std::ops::Range<u32>>>>,
    font_atlas: &mut FontAtlas,
    family: FamilyId,
    emoji_index: Option<&EmojiSheetIndex>,
) -> RepoLoad {
    try_load_repo_from_prefetched_with_atlas(
        root,
        prefetched,
        params,
        strategy,
        home,
        arena,
        folds,
        font_atlas,
        family,
        emoji_index,
    )
    .unwrap_or_else(|e| panic!("{e}"))
}

/// Fallible counterpart to [`load_file`]: returns `Err` on unreadable, non-UTF-8,
/// oversized, or budget-refused files instead of panicking.
pub fn try_load_file(
    path: &Path,
    copies: u32,
    params: &RepoParams,
    home: Option<&glyph_gpu::budget::SlotHome>,
) -> Result<RepoLoad, String> {
    let mut atlas = EngineAtlas::open(None)?;
    let emoji = atlas.emoji_source.clone();
    try_load_file_with_atlas(
        path,
        copies,
        params,
        home,
        &mut atlas.font_atlas,
        atlas.family,
        emoji.as_deref().map(|s| s.index()),
    )
}

/// [`try_load_file`] resolving glyphs into a caller-owned live [`FontAtlas`].
pub fn try_load_file_with_atlas(
    path: &Path,
    copies: u32,
    params: &RepoParams,
    home: Option<&glyph_gpu::budget::SlotHome>,
    font_atlas: &mut FontAtlas,
    family: FamilyId,
    emoji_index: Option<&EmojiSheetIndex>,
) -> Result<RepoLoad, String> {
    let started = Instant::now();
    let bytes = std::fs::read(path)
        .map_err(|e| format!("failed to read text file {}: {e}", path.display()))?;
    if std::str::from_utf8(&bytes).is_err() {
        return Err(format!(
            "{} is not valid UTF-8; the layout decodes well-formed UTF-8 only",
            path.display()
        ));
    }
    if bytes.len() as u64 > MAX_FILE_BYTES {
        return Err(format!(
            "{} is {} B, past the {} B per-item cap (the ordinal guard; a repo walk skips such a file)",
            path.display(),
            bytes.len(),
            MAX_FILE_BYTES
        ));
    }
    let file_name = path.file_name().map_or_else(
        || path.display().to_string(),
        |n| n.to_string_lossy().into_owned(),
    );
    // The pick path re-reads `root/rel_path` from disk, so the root is the
    // file's own directory and the file its one walked entry.
    let root = path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or(Path::new("."));
    let mut walk = WalkResult::from_files(vec![RepoFile::in_memory(file_name, bytes)]);
    walk.walk_dur = started.elapsed();
    let file_params = walk
        .files
        .iter()
        .map(|f| file_item_params(params, f.bytes.len(), f.newline_count))
        .collect();
    let plan = ViewPlan {
        buffer_of_view: vec![0; copies.max(1) as usize],
        placement: Placement::Tiled,
    };
    try_load_views_with_atlas(
        root,
        PrefetchedRepo {
            walk,
            file_params,
            hyper_data: None,
        },
        plan,
        params,
        Strategy::default(),
        home,
        GlyphArena::new(),
        None,
        font_atlas,
        family,
        emoji_index,
    )
}

pub fn load_file(
    path: &Path,
    copies: u32,
    params: &RepoParams,
    home: Option<&glyph_gpu::budget::SlotHome>,
) -> RepoLoad {
    try_load_file(path, copies, params, home).unwrap_or_else(|e| panic!("{e}"))
}

/// [`load_file`] resolving glyphs into a caller-owned live [`FontAtlas`].
pub fn load_file_with_atlas(
    path: &Path,
    copies: u32,
    params: &RepoParams,
    home: Option<&glyph_gpu::budget::SlotHome>,
    font_atlas: &mut FontAtlas,
    family: FamilyId,
    emoji_index: Option<&EmojiSheetIndex>,
) -> RepoLoad {
    try_load_file_with_atlas(path, copies, params, home, font_atlas, family, emoji_index)
        .unwrap_or_else(|e| panic!("{e}"))
}

/// Texts held in memory, laid out as a repo load with one view each, every
/// view at the world offset its caller gives (2026-10-31).
pub fn load_texts(
    texts: Vec<(String, Vec<u8>)>,
    offsets: Vec<[f32; 3]>,
    params: &RepoParams,
    home: Option<&glyph_gpu::budget::SlotHome>,
) -> Result<RepoLoad, String> {
    let mut atlas = EngineAtlas::open(None)?;
    let emoji = atlas.emoji_source.clone();
    load_texts_with_atlas(
        texts,
        offsets,
        params,
        home,
        &mut atlas.font_atlas,
        atlas.family,
        emoji.as_deref().map(|s| s.index()),
    )
}

/// [`load_texts`] resolving glyphs into a caller-owned live [`FontAtlas`].
pub fn load_texts_with_atlas(
    texts: Vec<(String, Vec<u8>)>,
    offsets: Vec<[f32; 3]>,
    params: &RepoParams,
    home: Option<&glyph_gpu::budget::SlotHome>,
    font_atlas: &mut FontAtlas,
    family: FamilyId,
    emoji_index: Option<&EmojiSheetIndex>,
) -> Result<RepoLoad, String> {
    let started = Instant::now();
    if texts.len() != offsets.len() {
        return Err(format!(
            "{} texts and {} offsets: one offset per text",
            texts.len(),
            offsets.len()
        ));
    }
    let mut seen = std::collections::HashSet::new();
    for (rel_path, bytes) in &texts {
        if !seen.insert(rel_path.as_str()) {
            return Err(format!("two texts are named {rel_path}"));
        }
        if std::str::from_utf8(bytes).is_err() {
            return Err(format!(
                "{rel_path} is not valid UTF-8; the layout decodes well-formed UTF-8 only"
            ));
        }
        if bytes.len() as u64 > MAX_FILE_BYTES {
            return Err(format!(
                "{rel_path} is {} B, past the {MAX_FILE_BYTES} B per-item cap",
                bytes.len()
            ));
        }
    }
    let mut walk = WalkResult::from_files(
        texts
            .into_iter()
            .map(|(rel_path, bytes)| RepoFile::in_memory(rel_path, bytes))
            .collect(),
    );
    walk.walk_dur = started.elapsed();
    let file_params = walk
        .files
        .iter()
        .map(|f| file_item_params(params, f.bytes.len(), f.newline_count))
        .collect();
    let plan = ViewPlan {
        buffer_of_view: (0..walk.files.len() as u32).collect(),
        placement: Placement::Given(offsets),
    };
    try_load_views_with_atlas(
        Path::new("."),
        PrefetchedRepo {
            walk,
            file_params,
            hyper_data: None,
        },
        plan,
        params,
        Strategy::default(),
        home,
        GlyphArena::new(),
        None,
        font_atlas,
        family,
        emoji_index,
    )
}

/// Which walked file each view reads, and how the views are placed
/// (2026-10-11). A repo load is one view per file, placed by the layout
/// controller (shelf, carrel or library); `--render-file FILE --copies N`
/// is N views over its one file, tiled — the first producer with several
/// views over one buffer (`glyph_scene_data::views`).
struct ViewPlan {
    /// View `v` reads walked file `buffer_of_view[v]`.
    buffer_of_view: Vec<u32>,
    placement: Placement,
}

enum Placement {
    /// `LayoutController::from_mode(params.layout_mode)`: a repo load.
    Controller,
    /// [`tile_views`]: `--render-file`.
    Tiled,
    /// [`place_views`]: each view at the offset its caller gave
    /// ([`load_texts`]).
    Given(Vec<[f32; 3]>),
}

/// The fallible loader proper, over a [`ViewPlan`] and live [`FontAtlas`].
#[expect(
    clippy::too_many_arguments,
    reason = "the loader behind the repo-load entry points: the walk, the plan, device/arena/folds, and live FontAtlas inputs"
)]
fn try_load_views_with_atlas(
    root: &Path,
    prefetched: PrefetchedRepo,
    plan: ViewPlan,
    params: &RepoParams,
    strategy: Strategy,
    home: Option<&glyph_gpu::budget::SlotHome>,
    mut arena: GlyphArena,
    folds: Option<&std::collections::HashMap<String, Vec<std::ops::Range<u32>>>>,
    font_atlas: &mut FontAtlas,
    family: FamilyId,
    emoji_index: Option<&EmojiSheetIndex>,
) -> Result<RepoLoad, String> {
    let PrefetchedRepo {
        walk,
        file_params,
        hyper_data: _,
    } = prefetched;
    let view_count = plan.buffer_of_view.len();

    let _load = tracing::info_span!(
        "repo.load",
        files = walk.files.len(),
        bytes = walk.total_bytes,
        ?strategy,
    )
    .entered();
    let walk_dur = walk.walk_dur;

    let mut stage_dur = std::time::Duration::ZERO;
    // Every load paints flat (2026-10-11): the lexical syntax heuristic is
    // retired, and colour arrives afterwards as byte spans (`--highlight`,
    // the seam's style runs), never guessed at load.
    let paint_mode = Paint::Flat(glyph_layout::layout::DEFAULT_COLOR_PACKED);

    let group_rows = group_rows_of_views(view_count);
    let items: Vec<LayoutItem<'_>> = plan
        .buffer_of_view
        .iter()
        .enumerate()
        .map(|(view, &buffer)| LayoutItem {
            bytes: &walk.files[buffer as usize].bytes,
            params: file_params[buffer as usize],
            group_id: group_rows.of_view[view],
            paint: paint_mode,
        })
        .collect();

    // Every strategy runs HyperLayout against the live FontAtlas + TrieSnapshot;
    // with a GPU home it emits straight into DerivedField host blocks.
    // Flat-painted loads derive far-LOD backdrop tints purely from file
    // extension + glyph density (`into_staged`), never reading per-glyph
    // `emoji_tint_pairs`, so skip collecting them during Pass 2.
    let painted_flat = matches!(paint_mode, Paint::Flat(_));
    let mut backend = match home {
        Some(home) => {
            glyph_layout::layout::LayoutEngine::hyper_for_field(home.clone(), params.field_mode)
        }
        None => glyph_layout::layout::LayoutEngine::hyper(),
    }
    .with_emoji_tints(!painted_flat);
    let mut snapshot = TrieSnapshot::new(font_atlas, family, Face::Regular, emoji_index);
    let t = Instant::now();
    let sp_backend = tracing::info_span!("repo.backend").entered();
    let (mut placements, miss_stats) = backend
        .run_with_atlas(&items, &mut arena, font_atlas, &mut snapshot)
        .map_err(|e| e.to_string())?;
    drop(sp_backend);
    let backend_dur = t.elapsed();
    if miss_stats.scalar_misses > 0 || miss_stats.sequence_misses > 0 {
        log::debug!(
            "hyper pass1 misses: {} scalar, {} sequence ({} chunks rerun)",
            miss_stats.scalar_misses,
            miss_stats.sequence_misses,
            miss_stats.chunks_rerun,
        );
    }

    let t_fold_phase = Instant::now();
    // ── P2a: fold compaction ────────────────────────────────────────────
    // Folded files' slices are rebuilt from their compacted record streams
    // (records re-derived on the cached engine — the fold is a pure function
    // of bytes, so this re-run is bit-identical to what staged the arena);
    // the whole arena is then re-spliced with running slot bases so every
    // item's slice stays contiguous. Unfolded files' slices pass through
    // untouched. Runs ONLY when at least one file carries folds — the
    // golden paths never enter this block.
    if folds.is_some_and(|f| f.values().any(|v| !v.is_empty())) {
        let folds = folds.unwrap();
        let mut old = arena.into_instances();
        let mut rebuilt: Vec<GlyphInstance> = Vec::with_capacity(old.len());
        let mut running: u32 = 0;
        let mut dropped_total = 0usize;
        for (view, &buffer) in plan.buffer_of_view.iter().enumerate() {
            let buffer = buffer as usize;
            let f = &walk.files[buffer];
            let placement = &mut placements[view];
            let base = placement.slot_base as usize;
            let count = placement.slot_count as usize;
            let fold_lines = folds.get(&f.rel_path).filter(|v| !v.is_empty());
            // THE PAGINATION BOUNDARY (found live, 2026-09-26): this repo's
            // layout fans long files into side-by-side PAGES (page_rows 128,
            // bands stacked) — y is not a row ladder across pages, so the
            // renderer-side empirical shift manufactures overlap on
            // paginated files. Renderer compaction is sound ONLY on
            // single-page files; a paginated file keeps its folds SKIPPED
            // and a loud log, until folds become ENGINE-level layout input
            // (queued: the durable design — pagination, wrapping, everything
            // recomputes when the fold feeds the layout).
            let paginated = {
                let item = &file_params[buffer];
                let newlines = f.newline_count;
                let rows_est = newlines
                    .max(f.bytes.len() / item.wrap_width.max(1) as usize)
                    .max(1);
                item.page_rows > 0 && rows_est > item.page_rows as usize
            };
            let fold_lines = if paginated { None } else { fold_lines };
            if paginated && folds.contains_key(&f.rel_path) {
                println!(
                    "fold: {} SKIPPED — paginated file (renderer compaction is \
                     single-page only; engine-level fold input is queued)",
                    f.rel_path
                );
            }
            let slice = match fold_lines {
                None => {
                    let slice = old[base..base + count].to_vec();
                    placement.slot_base = running;
                    running += placement.slot_count;
                    slice
                }
                Some(fold_lines) => {
                    let item = &file_params[buffer];
                    let records = rederive_cached(&f.bytes, item, &snapshot)
                        .map_err(|e| format!("fold: re-derive failed for {}: {e}", f.rel_path))?;
                    let (leaders, _, _, _) =
                        glyph_text::text::fold_leaders(&f.bytes, item.wrap_width, item.wrap_mode);
                    let starts = line_starts_of(&f.bytes);
                    let lines: Vec<u32> =
                        leaders.iter().map(|l| line_of_byte(l.0, &starts)).collect();
                    let folded = compact_folds(&records, fold_lines, &lines);
                    let mut slice = Vec::with_capacity(folded.records.len());
                    for r in &folded.records {
                        if r.glyph_id() == 0 {
                            continue; // blank: no slot, exactly as staging skips them
                        }
                        slice.push(GlyphInstance {
                            pos: [r.x(), r.y(), r.z()],
                            glyph_id: r.glyph_id(),
                            row: r.row(),
                            col: r.col(),
                            color: glyph_layout::layout::DEFAULT_COLOR_PACKED,
                            group_id: group_rows.of_view[view],
                            advance: r.advance(),
                            height: r.height(),
                            flags: 0,
                            _pad: 0,
                        });
                    }
                    dropped_total += folded.dropped;
                    placement.slot_base = running;
                    placement.slot_count = slice.len() as u32;
                    placement.record_count = folded.records.len() as u32;
                    placement.page = folded.page;
                    placement.ink = folded.ink;
                    running += placement.slot_count;
                    println!(
                        "fold: {} — {} line range(s), {} records dropped, {} slots remain",
                        f.rel_path,
                        fold_lines.len(),
                        folded.dropped,
                        placement.slot_count
                    );
                    slice
                }
            };
            rebuilt.extend(slice);
        }
        old = rebuilt;
        arena = GlyphArena::new();
        arena.reserve(old.len());
        for inst in old {
            arena.push(inst);
        }
        println!(
            "fold: {} record(s) dropped across the field; arena re-spliced to {} slots in {:?}",
            dropped_total,
            arena.len(),
            t_fold_phase.elapsed()
        );
    }

    let t = Instant::now();
    let sp_views = tracing::info_span!("repo.views").entered();
    let mut total_records = 0usize;
    let mut total_blanks = 0usize;
    let mut file_views: Vec<FileView> = Vec::with_capacity(view_count);
    for (view, &buffer) in plan.buffer_of_view.iter().enumerate() {
        let f = &walk.files[buffer as usize];
        let placed = &placements[view];
        total_records += placed.record_count as usize;
        total_blanks += (placed.record_count - placed.slot_count) as usize;
        let mut ink = placed.ink;
        if placed.slot_count == 0 || ink.min[0] > ink.max[0] {
            ink = glyph_layout::layout::InkExtent {
                min: [0.0; 3],
                max: [0.0; 3],
            };
        }
        let width = (ink.max[0] - ink.min[0]).max(0.0);
        let height = (ink.max[1] - ink.min[1]).max(0.0);

        file_views.push(FileView {
            rel_path: f.rel_path.clone(),
            dir: f.dir.clone(),
            buffer,
            group_id: group_rows.of_view[view],
            byte_len: f.bytes.len(),
            record_count: placed.record_count as usize,
            slot_base: placed.slot_base as usize,
            slot_count: placed.slot_count as usize,
            ink,
            width,
            height,
            z_min: ink.min[2],
            z_max: ink.max[2],
            offset: [0.0; 3],
            item: file_params[buffer as usize],
        });
    }
    let instances_len = arena.len();
    drop(sp_views);
    stage_dur += t.elapsed();

    // What the walk still has to say (counts, times, a tiled block's last
    // row), read once.
    let files_len = walk.files.len();
    let (walk_total_bytes, walk_skipped_large, walk_skipped_non_utf8, walk_dirs_visited) = (
        walk.total_bytes,
        walk.skipped_large,
        walk.skipped_non_utf8,
        walk.dirs_visited,
    );
    let ends_in_newline: Vec<bool> = plan
        .buffer_of_view
        .iter()
        .map(|&buffer| walk.files[buffer as usize].bytes.last() == Some(&b'\n'))
        .collect();

    let t = Instant::now();
    let sp_grid = tracing::info_span!("repo.layout").entered();
    let (controller, rows_in_view_order, bounds_min, bounds_max) = match plan.placement {
        Placement::Controller => {
            let mut controller =
                crate::layout_stack::LayoutController::from_mode(params.layout_mode, *params);
            let (rows, bounds_min, bounds_max) = controller.apply(&mut file_views);
            (Some(controller), rows, bounds_min, bounds_max)
        }
        Placement::Tiled => {
            let pages: Vec<glyph_layout::layout::PageExtent> =
                placements.iter().map(|p| p.page).collect();
            let (rows, bounds_min, bounds_max) = tile_views_with_metrics(
                &mut file_views,
                &pages,
                &ends_in_newline,
                params.line_height as f32,
                snapshot.metrics,
            );
            (None, rows, bounds_min, bounds_max)
        }
        Placement::Given(offsets) => {
            let (rows, bounds_min, bounds_max) = place_views(&mut file_views, &offsets);
            (None, rows, bounds_min, bounds_max)
        }
    };
    let groups = group_rows.table(rows_in_view_order);
    drop(sp_grid);
    let layout_dur = t.elapsed();

    let stats = LoadStats {
        walk: walk_dur,
        backend: backend_dur,
        phases: backend.phases(),
        stage: stage_dur,
        layout: layout_dur,
        files: files_len,
        bytes: walk_total_bytes,
        records: total_records,
        instances: instances_len,
        blanks: total_blanks,
        skipped_large: walk_skipped_large,
        skipped_non_utf8: walk_skipped_non_utf8,
        dirs_visited: walk_dirs_visited,
        strategy,
    };
    Ok(RepoLoad {
        arena,
        groups,
        files: file_views,
        bounds_min,
        bounds_max,
        stats,
        painted_flat,
        root: root.to_path_buf(),
        controller,
        trie: Arc::new(snapshot),
    })
}

impl RepoLoad {
    /// Whether [`Self::into_staged`] needs the atlas's `slot_ink_table`
    /// (`false` for flat-painted loads, whose far-LOD backdrop tint comes from
    /// file extension + glyph density rather than per-glyph emoji ink).
    #[inline]
    pub const fn needs_slot_ink(&self) -> bool {
        !self.painted_flat
    }

    /// Convert into the renderer's staged form. `focus` selects one file
    /// (first rel-path containing the substring) for the camera to frame.
    pub fn into_staged(self, focus: Option<&str>, slot_ink: &[Option<[f32; 4]>]) -> StagedText {
        let _sp = tracing::info_span!("repo.staged", files = self.files.len()).entered();
        log::info!(
            "field bounds: x [0, {:.0}], y [{:.0}, {:.1}] — {:.0}x{:.0} world units",
            self.bounds_max[0],
            self.bounds_min[1],
            self.bounds_max[1],
            self.bounds_max[0] - self.bounds_min[0],
            self.bounds_max[1] - self.bounds_min[1],
        );
        // One view per file (`glyph_scene_data::views`), view i being file i — the
        // item row of every per-item table here (the layout's placements,
        // tints and blocks, the item table, the pick
        // records) — and drawn with the file's group row, `v.group_id`.
        // Stage F: one cull segment per file — world AABB (group offset
        // applied, small margins for glyph overhang) + arena slot range +
        // the far-LOD backdrop tint derived from the file's own ink.
        // Stage G: the SAME local AABB goes into the pick table (pre-TRS; the
        // pick path applies the live group TRS itself).
        //
        // The tint fold reads Pass 2's tint inputs on the emitted path (no
        // 48 B records exist there) and the arena chunks on the 48 B paths;
        // same values in the same slot order either way, so the tints are
        // bit-identical.
        let tint_stream: Option<&[u32]> = None;
        let chunks = if self.arena.emitted_slots().is_none() {
            self.arena.instance_chunks()
        } else {
            Vec::new()
        };
        let is_flat = self.painted_flat;
        let file_tints = self.arena.emitted_slots().map(|d| &d.file_tints);
        let file_blocks = self.arena.emitted_slots().map(|d| &d.file_blocks);
        let emoji_tint_pairs = self.arena.emitted_slots().map(|d| &d.emoji_tint_pairs);
        // The file's group scale (1 in every mode but the library, whose fit
        // rides in the group). Applied as `offset + local * s`, so at s = 1
        // every expression below is the unscaled one bit for bit.
        let groups = &self.groups;
        let scale_of = |v: &FileView| -> [f32; 3] {
            groups
                .get(v.group_id as usize)
                .map_or([1.0; 3], |g| [g.cols[3][0], g.cols[3][1], g.cols[3][2]])
        };
        let metrics = self.trie.metrics;
        let cell_area = f64::from(glyph_scene_data::glyph_cell_area(metrics));
        let seg_of = |view: usize, v: &FileView| {
            let s = scale_of(v);
            let tint = if is_flat {
                let area = (v.width as f64 * v.height as f64).max(1e-3);
                let ink_frac = (v.slot_count as f64 * cell_area / area).min(1.0);
                let e = (ink_frac * glyph_config::settings().lod.backdrop_gain as f64).min(1.0);
                let rgb = extension_tint(&v.rel_path);
                [rgb[0], rgb[1], rgb[2], e as f32]
            } else {
                let fast_tint = file_tints.and_then(|t| t.get(view));
                match fast_tint {
                    Some(acc) if !acc.has_emoji => {
                        let accum = glyph_scene_data::SegTintAccum::from_parts(
                            acc.sum, acc.cells, slot_ink,
                        );
                        accum.finish(v.slot_count, v.width, v.height, metrics)
                    }
                    _ => {
                        // The file's slot range folded in arena order: chunk slices
                        // ascend and concatenate exactly, so a range that straddles a
                        // chunk boundary tints bit-identically to the contiguous fold.
                        let mut tint = glyph_scene_data::SegTintAccum::new(slot_ink);
                        let want = v.slot_base..v.slot_base + v.slot_count;
                        // An emitted arena: Pass 2 captured this item's
                        // (glyph, color) pairs, its whole slot range in slot
                        // order, so no emitted slot is read back.
                        let emitted_pairs = emoji_tint_pairs
                            .and_then(|e| e.get(view))
                            .filter(|p| !p.is_empty());
                        if let Some(pairs) = emitted_pairs {
                            debug_assert_eq!(pairs.len(), v.slot_count * 2);
                            tint.add_tint(pairs);
                        } else if let Some(tp) = tint_stream {
                            tint.add_tint(&tp[want.start * 2..want.end * 2]);
                        } else {
                            let mut base = 0usize;
                            for chunk in &chunks {
                                let lo = want.start.max(base);
                                let hi = want.end.min(base + chunk.len());
                                if lo < hi {
                                    tint.add(&chunk[lo - base..hi - base]);
                                }
                                base += chunk.len();
                            }
                        }
                        tint.finish(v.slot_count, v.width, v.height, metrics)
                    }
                }
            };
            let fast_blocks = file_blocks.and_then(|fb| fb.get(view));
            let blocks = if let Some(fbs) = fast_blocks {
                fbs.iter()
                    .map(|lb| glyph_scene_data::BlockCull {
                        min: [
                            v.offset[0] + lb.min[0] * s[0]
                                - glyph_scene_data::BLOCK_CULL_PAD_MIN[0] * s[0],
                            v.offset[1] + lb.min[1] * s[1]
                                - glyph_scene_data::BLOCK_CULL_PAD_MIN[1] * s[1],
                            v.offset[2] + lb.min[2] * s[2]
                                - glyph_scene_data::BLOCK_CULL_PAD_MIN[2] * s[2],
                        ],
                        max: [
                            v.offset[0]
                                + lb.max[0] * s[0]
                                + glyph_scene_data::BLOCK_CULL_PAD_MAX[0] * s[0],
                            v.offset[1]
                                + lb.max[1] * s[1]
                                + glyph_scene_data::BLOCK_CULL_PAD_MAX[1] * s[1],
                            v.offset[2]
                                + lb.max[2] * s[2]
                                + glyph_scene_data::BLOCK_CULL_PAD_MAX[2] * s[2],
                        ],
                        slot_base: (v.slot_base as u32) + lb.slot_base,
                        slot_count: lb.slot_count,
                    })
                    .collect()
            } else {
                build_file_blocks(v, s, &chunks)
            };
            glyph_scene_data::SegCull {
                min: [
                    v.offset[0] + v.ink.min[0] * s[0]
                        - glyph_scene_data::SEG_CULL_PAD_MIN[0] * s[0],
                    v.offset[1] + v.ink.min[1] * s[1]
                        - glyph_scene_data::SEG_CULL_PAD_MIN[1] * s[1],
                    v.offset[2] + v.ink.min[2] * s[2],
                ],
                max: [
                    v.offset[0]
                        + v.ink.max[0] * s[0]
                        + glyph_scene_data::SEG_CULL_PAD_MAX[0] * s[0],
                    v.offset[1]
                        + v.ink.max[1] * s[1]
                        + glyph_scene_data::SEG_CULL_PAD_MAX[1] * s[1],
                    v.offset[2] + v.ink.max[2] * s[2],
                ],
                slot_base: v.slot_base as u32,
                slot_count: v.slot_count as u32,
                tint,
                blocks,
            }
        };
        // seg_tint re-reads the whole arena, one file's slice at a time —
        // ~500 ms serial on the glyph3d-js repo (1,306 files). Shard by file
        // range: per-segment sums are independent and the per-worker results
        // concatenate in file order, so the table is bit-identical. Small
        // repos stay serial (thread spawn would cost more than the pass).
        let sp_segments = tracing::info_span!("repo.segments").entered();
        let segments: Vec<glyph_scene_data::SegCull> = {
            use rayon::prelude::*;
            self.files
                .par_iter()
                .enumerate()
                .map(|(view, v)| seg_of(view, v))
                .collect()
        };
        drop(sp_segments);
        let pick_files: Vec<glyph_scene_data::PickFileInfo> = self
            .files
            .iter()
            .map(|v| glyph_scene_data::PickFileInfo {
                rel_path: v.rel_path.clone(),
                item: v.item,
                aabb_min: [
                    v.ink.min[0] - glyph_scene_data::SEG_CULL_PAD_MIN[0],
                    v.ink.min[1] - glyph_scene_data::SEG_CULL_PAD_MIN[1],
                    v.ink.min[2] - glyph_scene_data::PICK_AABB_PAD_Z,
                ],
                aabb_max: [
                    v.ink.max[0] + glyph_scene_data::SEG_CULL_PAD_MAX[0],
                    v.ink.max[1] + glyph_scene_data::SEG_CULL_PAD_MAX[1],
                    v.ink.max[2] + glyph_scene_data::PICK_AABB_PAD_Z,
                ],
            })
            .collect();
        let mut focus_bounds = None;
        if let Some(needle) = focus {
            if let Some(v) = self.files.iter().find(|v| v.rel_path.contains(needle)) {
                let s = scale_of(v);
                let cx = v.offset[0] + (v.ink.min[0] + v.ink.max[0]) * 0.5 * s[0];
                let cy = v.offset[1] + (v.ink.min[1] + v.ink.max[1]) * 0.5 * s[1];
                let hw = ((v.ink.max[0] - v.ink.min[0]) * s[0]).max(1.0) * 0.5;
                let hh = ((v.ink.max[1] - v.ink.min[1]) * s[1]).max(1.0) * 0.5;
                focus_bounds = Some(([cx, cy], [hw, hh]));
                log::info!(
                    "focus: {} ({}x{} records, page {:.3}x{:.3} world units)",
                    v.rel_path,
                    v.record_count,
                    v.slot_count,
                    v.width,
                    v.height,
                );
            } else {
                log::warn!("focus: no file path contains {needle:?} — fitting the whole field");
            }
        }
        let views = glyph_scene_data::views::Views::new(
            self.files
                .iter()
                .enumerate()
                .map(|(view, v)| {
                    let (local_min, local_max) = segment_local_box(v);
                    glyph_scene_data::views::View {
                        buffer: v.buffer,
                        bytes: 0..v.byte_len as u32,
                        recipe: glyph_field::ItemParamsGpu::from(&v.item),
                        group_row: v.group_id,
                        segment: view as u32,
                        slots: v.slot_base as u32..(v.slot_base + v.slot_count) as u32,
                        local_min,
                        local_max,
                    }
                })
                .collect(),
        );
        let arena = self.arena;
        StagedText {
            glyphs_emitted: arena.len(),
            codepoints_decoded: self.stats.records,
            missing_or_bitmap: self.stats.blanks,
            segments,
            instances: arena,
            groups: self.groups,
            bounds_min: self.bounds_min,
            bounds_max: self.bounds_max,
            focus_bounds,
            pick: Some(glyph_scene_data::PickContext {
                root: self.root,
                files: pick_files,
                // Envelope-owned content is the CALLER's to inject (it owns
                // the bytes); disk scenes re-derive from root. Same for the
                // fold set (P2a) — the loader's compacted field is the
                // caller's to describe back.
                content: None,
                folds: std::collections::HashMap::new(),
            }),
            controller: self.controller,
            views,
            trie: Some(self.trie),
        }
    }

    pub fn print_stats(&self) {
        let s = &self.stats;
        let mb = s.bytes as f64 / 1e6;
        println!(
            "repo: {} files, {:.1} MB source ({} dirs walked, {} skipped >{} MiB, {} skipped non-UTF-8)",
            s.files,
            mb,
            s.dirs_visited,
            s.skipped_large,
            MAX_FILE_BYTES >> 20,
            s.skipped_non_utf8,
        );
        println!(
            "repo: {} engine records -> {} glyph instances ({} blank/missing dropped) \
             | backend: {}",
            s.records,
            s.instances,
            s.blanks,
            match s.strategy {
                Strategy::Batched => "hyper/batched",
                Strategy::PerItem => "hyper/per-item",
                Strategy::Direct => "hyper/direct",
                Strategy::Hyper => "hyper-rust (parallel direct)",
            },
        );
        println!(
            "phases: walk {:.3}s | backend {:.3}s ({:.1} MB/s, {}) \
             | stage {:.3}s | layout {:.3}s | total {:.3}s",
            s.walk.as_secs_f64(),
            s.backend.as_secs_f64(),
            mb / s.backend.as_secs_f64().max(1e-9),
            // Naming what ran, not what usually runs: there is no host
            // compaction on the direct path, and a fixed parenthetical is the
            // same "a name that is not what happened" defect the engine line
            // below was split to fix.
            if s.strategy.materializes_records() {
                "compaction included"
            } else {
                "instances written in place"
            },
            s.stage.as_secs_f64(),
            s.layout.as_secs_f64(),
            (s.walk + s.backend + s.stage + s.layout).as_secs_f64(),
        );
        // The split the plan's item 3 is a decision about. `unattributed` is
        // the part of `backend` these four timers did not claim; it should be
        // near zero, and if it is not, one of them is measuring the wrong span.
        //
        // A STAGE THAT DOES NOT EXIST PRINTS `n/a`, NOT `0.000s`. On the direct
        // path there is no readback and no host compaction at all, and a zero
        // there reads exactly like a stage that ran and was fast — the same
        // ambiguity that made `fold` look like the fold for a day. Only the
        // person who built the path knows which zero is which, and they are not
        // the person who reads this next.
        let p = s.phases;
        let attributed = p.fold + p.readback() + p.compact;
        let absent = !s.strategy.materializes_records();
        let secs = |d: Duration| {
            if absent {
                "n/a".to_string()
            } else {
                format!("{:.3}s", d.as_secs_f64())
            }
        };
        println!(
            "  backend: fold {:.3}s | readback {} (alloc {} + copy {}, {}) \
             | compact {} | unattributed {:.3}s",
            p.fold.as_secs_f64(),
            secs(p.readback()),
            secs(p.readback_alloc),
            secs(p.readback_copy),
            if absent {
                "no wire record on this path".to_string()
            } else {
                format!("{:.2} GB", (s.records * 32) as f64 / 1.073_741_824e9)
            },
            secs(p.compact),
            s.backend.saturating_sub(attributed).as_secs_f64(),
        );
        // `fold` above is the whole backend call. This is what the backend
        // says it spent inside it — largest lane first, and `unattributed`
        // here catches the part of the call no engine lane claims.
        //
        // Zero-valued engine lanes are ELIDED rather than printed as 0.000s,
        // for the same reason: a lane absent from this line did not run on
        // this path, so which lanes appear is itself the statement of which
        // route the load took. (No backend reports lanes today —
        // `engine_ranked` is empty — so the line carries only
        // `unattributed`.)
        let ranked = p.engine_ranked();
        let eng_sum: Duration = ranked.iter().map(|(_, d)| *d).sum();
        print!("  engine:");
        for (name, d) in ranked.iter().filter(|(_, d)| !d.is_zero()) {
            print!(" {} {:.3}s", name, d.as_secs_f64());
        }
        println!(
            " | unattributed {:.3}s",
            p.fold.saturating_sub(eng_sum).as_secs_f64()
        );
    }
}

/// Which group row each view draws with. A load files view `i` under row
/// `i`; `GLYPH_PERMUTE_GROUP_ROWS=1` is the step-A witness of the view
/// registry (2026-10-11, `glyph_scene_data::views`): it files them in REVERSE under
/// rows `1..=n` and leaves row 0 a spare identity row, so no view's group
/// row equals its index and the table has a row no view draws with. Every
/// reader that still assumed the two equal draws the wrong file there
/// (`native/tests/view_registry.rs` renders both and compares the pixels).
struct GroupRows {
    of_view: Vec<u32>,
    count: usize,
}

fn group_rows_of_views(view_count: usize) -> GroupRows {
    if std::env::var_os("GLYPH_PERMUTE_GROUP_ROWS").is_some_and(|v| v == "1") {
        log::warn!("GLYPH_PERMUTE_GROUP_ROWS=1: {view_count} views filed under group rows in reverse, row 0 spare");
        GroupRows {
            of_view: (0..view_count).map(|i| (view_count - i) as u32).collect(),
            count: view_count + 1,
        }
    } else {
        GroupRows {
            of_view: (0..view_count as u32).collect(),
            count: view_count,
        }
    }
}

impl GroupRows {
    /// The group table from the layout's rows, which come one per view in
    /// view order (`LayoutController::apply`, `tile_views`): row
    /// `of_view[i]` takes view `i`'s; a row no view draws with stays the
    /// identity.
    fn table(&self, rows_in_view_order: Vec<GroupRow>) -> Vec<GroupRow> {
        assert_eq!(
            rows_in_view_order.len(),
            self.of_view.len(),
            "the layout returns one group row per view"
        );
        let mut table = vec![GroupRow::identity([0.0; 3]); self.count];
        for (row, &group_row) in rows_in_view_order.into_iter().zip(&self.of_view) {
            table[group_row as usize] = row;
        }
        table
    }
}

/// A file's cull box in its own frame: the `SegCull` box `into_staged`
/// builds (ink plus the segment pads, no z pad) before the group's T·R·S,
/// so `offset + local * scale` is that segment.
fn segment_local_box(v: &FileView) -> ([f32; 3], [f32; 3]) {
    use glyph_scene_data::{SEG_CULL_PAD_MAX, SEG_CULL_PAD_MIN};
    (
        [
            v.ink.min[0] - SEG_CULL_PAD_MIN[0],
            v.ink.min[1] - SEG_CULL_PAD_MIN[1],
            v.ink.min[2],
        ],
        [
            v.ink.max[0] + SEG_CULL_PAD_MAX[0],
            v.ink.max[1] + SEG_CULL_PAD_MAX[1],
            v.ink.max[2],
        ],
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Flat-painted repo loads derive far-LOD backdrop tints from file
    /// extension + glyph density and never consume `emoji_tint_pairs`, so
    /// `try_load_views_with_atlas` wires `with_emoji_tints(false)` and skips
    /// per-glyph tint pair collection. Colored (`Paint::ByteSpans` /
    /// `Paint::PerRecord`) layouts keep emoji tint tracking enabled by default.
    #[test]
    fn flat_paint_repo_load_skips_emoji_tint_pairs_while_colored_paint_retains_them() {
        let mut atlas = EngineAtlas::open_default();
        let emoji = atlas.emoji_source.clone();
        let emoji_idx = emoji.as_deref().map(|s| s.index());
        let src =
            b"fn main() { /* \xF0\x9F\x94\xA5 \xF0\x9F\x9A\x80 \xF0\x9F\x8E\x89 */ let x = 42; }\n"
                .to_vec();
        let params = RepoParams::default();
        let home = glyph_gpu::budget::SlotHome::host();

        // 1. Flat-painted repo load via `load_texts_with_atlas` (Derived emitted path).
        let flat_load = load_texts_with_atlas(
            vec![("emoji_sample.rs".to_string(), src.clone())],
            vec![[0.0; 3]],
            &params,
            Some(&home),
            &mut atlas.font_atlas,
            atlas.family,
            emoji_idx,
        )
        .expect("flat repo load");
        assert!(flat_load.painted_flat);
        assert!(!flat_load.needs_slot_ink());
        let flat_emitted = flat_load
            .arena
            .emitted_slots()
            .expect("Derived host home must emit HostSlots");
        assert!(
            flat_emitted.file_tints.iter().any(|t| t.has_emoji),
            "fixture must trigger emoji detection so skipping pairs is non-vacuous"
        );
        assert!(
            flat_emitted.emoji_tint_pairs.iter().all(Vec::is_empty),
            "Paint::Flat repo load must skip emoji_tint_pairs collection"
        );
        let flat_slots_count = flat_load.files[0].slot_count;
        assert!(flat_slots_count > 10);

        // Verify staging flat load with empty slot_ink produces the exact same
        // extension-based far-LOD tint as staging with a populated slot_ink table.
        let slot_ink = atlas.slot_ink_table();
        let flat_load_b = load_texts_with_atlas(
            vec![("emoji_sample.rs".to_string(), src.clone())],
            vec![[0.0; 3]],
            &params,
            Some(&home),
            &mut atlas.font_atlas,
            atlas.family,
            emoji_idx,
        )
        .expect("second flat repo load");
        let staged_empty_ink = flat_load.into_staged(None, &[]);
        let staged_full_ink = flat_load_b.into_staged(None, &slot_ink);
        assert_eq!(
            staged_empty_ink.segments[0].tint, staged_full_ink.segments[0].tint,
            "flat-painted staging must not depend on slot_ink_table"
        );

        // 2. Colored (`Paint::ByteSpans`) layout through `LayoutEngine::hyper_for_field`
        //    retains full per-glyph `(glyph_id, color)` emoji tint pairs by default.
        let style_runs = [glyph_scene_data::layout_types::ByteSpan {
            start: 0,
            end: src.len() as u32,
            color: 0xFFFF_CC88,
        }];
        let item_params = file_item_params(&params, src.len(), 1);
        let colored_items = [LayoutItem {
            bytes: &src,
            params: item_params,
            group_id: 0,
            paint: Paint::ByteSpans(&style_runs),
        }];
        let mut colored_engine =
            glyph_layout::layout::LayoutEngine::hyper_for_field(home, params.field_mode);
        let mut colored_arena = GlyphArena::new();
        let mut snapshot = TrieSnapshot::new(
            &mut atlas.font_atlas,
            atlas.family,
            Face::Regular,
            emoji_idx,
        );
        let (placements, _) = colored_engine
            .run_with_atlas(
                &colored_items,
                &mut colored_arena,
                &mut atlas.font_atlas,
                &mut snapshot,
            )
            .expect("colored layout");
        let colored_emitted = colored_arena
            .emitted_slots()
            .expect("colored Derived layout must emit HostSlots");
        assert!(colored_emitted.file_tints[0].has_emoji);
        assert_eq!(
            colored_emitted.emoji_tint_pairs[0].len(),
            placements[0].slot_count as usize * 2,
            "colored layout must retain full (glyph_id, color) emoji tint pairs"
        );
        assert_eq!(placements[0].slot_count as usize, flat_slots_count);
    }
}
