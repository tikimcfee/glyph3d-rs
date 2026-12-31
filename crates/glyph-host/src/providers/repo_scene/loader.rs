//! Background `+Repo` walk, HyperLayout, and CPU-staging worker for [`super::Scene3DProvider`].

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{mpsc, Arc, Mutex};
use std::thread;

use glyph_engine::repo::walk_only_prefetched_with_limits;
use glyph_engine::text_scene::StagedText;
use glyph_engine::RepoWalkLimits;
use glyph_gpu::budget::SlotHome;
use glyph_layout::repo::Strategy;
use glyph_gpu::SharedGlyphAtlas;
use glyph_text::TrieSnapshot;
use glyph_wm::SurfaceId;

use super::preflight::{default_stage_repo_params, format_stage_walk_error};

/// CPU-staged 3D repository payload built on a background worker thread (`Send`, zero GPU
/// objects), ready to attach to a [`super::Scene3DProvider`] on the main UI thread.
pub struct StagedRepoPayload {
    pub staged: StagedText,
    pub trie: Arc<TrieSnapshot>,
    pub source_files: usize,
    pub source_bytes: usize,
    pub dirs_visited: usize,
    pub walk_ms: f64,
    pub layout_ms: f64,
    pub stage_ms: f64,
}

/// Event posted from a background `+Repo` loader thread back to [`crate::app::StageApp`]
/// paired with an event-loop wake (zero polling timers).
pub struct RepoLoadCompletion {
    pub surface_id: SurfaceId,
    pub load_id: u64,
    pub repo_dir: PathBuf,
    pub result: Result<StagedRepoPayload, String>,
}

/// Optional test synchronization hook invoked on the background `+Repo` worker at
/// `"before_walk"` and `"after_walk"` for deterministic barrier-based tests.
#[cfg(test)]
pub type RepoLoadStageHook = Arc<dyn Fn(&str) + Send + Sync>;

/// Active background load handle stored on a loading [`super::Scene3DProvider`] so closing the
/// window or reloading the shared atlas cancels stale work cleanly.
pub(super) struct ActiveRepoLoad {
    pub(super) load_id: u64,
    pub(super) cancel: Arc<AtomicBool>,
}

/// What a background load needs from the host. A [`super::Scene3DProvider`] keeps it for as long as
/// its window lives, so the scene can be loaded again off the frame's thread when the glyph
/// atlas it was laid out against is replaced.
pub(super) struct RepoLoader {
    pub(super) limits: RepoWalkLimits,
    pub(super) tx: mpsc::Sender<RepoLoadCompletion>,
    pub(super) wake: Arc<dyn Fn() + Send + Sync>,
    #[cfg(test)]
    pub(super) on_stage: Option<RepoLoadStageHook>,
}

/// Self-contained specification for spawning one background `+Repo` loader thread.
pub(super) struct RepoLoadJob {
    pub(super) surface_id: SurfaceId,
    pub(super) load_id: u64,
    pub(super) repo_dir: PathBuf,
    pub(super) canon_dir: PathBuf,
    pub(super) home: SlotHome,
    pub(super) shared_atlas: Arc<Mutex<SharedGlyphAtlas>>,
    pub(super) limits: RepoWalkLimits,
    pub(super) cancel: Arc<AtomicBool>,
    pub(super) tx: mpsc::Sender<RepoLoadCompletion>,
    pub(super) wake: Arc<dyn Fn() + Send + Sync>,
    #[cfg(test)]
    pub(super) on_stage: Option<RepoLoadStageHook>,
}

impl RepoLoadJob {
    pub(super) fn spawn(self) {
        let Self {
            surface_id,
            load_id,
            repo_dir,
            canon_dir,
            home,
            shared_atlas,
            limits,
            cancel,
            tx,
            wake,
            #[cfg(test)]
            on_stage,
        } = self;
        let tx_err = tx.clone();
        let wake_err = Arc::clone(&wake);
        let repo_dir_err = repo_dir.clone();
        let spawned = thread::Builder::new()
            .name(format!("stage-repo-load-{}", surface_id.0))
            .spawn(move || {
                let outcome = run_background_repo_load(
                    &canon_dir,
                    &home,
                    &shared_atlas,
                    limits,
                    &cancel,
                    #[cfg(test)]
                    on_stage.as_deref(),
                );
                if let Some(result) = outcome {
                    if !cancel.load(Ordering::Acquire) {
                        let _ = tx.send(RepoLoadCompletion {
                            surface_id,
                            load_id,
                            repo_dir,
                            result,
                        });
                        wake();
                    }
                }
            });
        if let Err(err) = spawned {
            let _ = tx_err.send(RepoLoadCompletion {
                surface_id,
                load_id,
                repo_dir: repo_dir_err,
                result: Err(format!("failed spawning 3D repo loader thread: {err}")),
            });
            wake_err();
        }
    }
}

fn run_background_repo_load(
    canon_dir: &Path,
    home: &SlotHome,
    shared_atlas: &Arc<Mutex<SharedGlyphAtlas>>,
    limits: RepoWalkLimits,
    cancel: &AtomicBool,
    #[cfg(test)] on_stage: Option<&(dyn Fn(&str) + Send + Sync)>,
) -> Option<Result<StagedRepoPayload, String>> {
    if cancel.load(Ordering::Acquire) {
        return None;
    }
    #[cfg(test)]
    if let Some(hook) = on_stage {
        hook("before_walk");
    }
    if cancel.load(Ordering::Acquire) {
        return None;
    }

    let params = default_stage_repo_params();
    // Phase 1: single-pass bounded walk + parallel Rayon file reads.
    // Never holds `shared_atlas` or `shared_pipelines` across filesystem I/O.
    let prefetched = match walk_only_prefetched_with_limits(canon_dir, params, limits) {
        Ok(p) => p,
        Err(err) => return Some(Err(format_stage_walk_error(err))),
    };
    let source_files = prefetched.walk.files.len();
    let source_bytes = prefetched.walk.total_bytes;
    let dirs_visited = prefetched.walk.dirs_visited;
    let walk_ms = prefetched.walk.walk_dur.as_secs_f64() * 1000.0;

    #[cfg(test)]
    if let Some(hook) = on_stage {
        hook("after_walk");
    }
    if cancel.load(Ordering::Acquire) {
        return None;
    }

    // Phase 2: HyperLayout against the shared FontAtlas.
    // Lock ordering invariant: this worker never touches `shared_pipelines` (which always
    // precedes `shared_atlas` on the render path), so acquiring only `shared_atlas` here
    // cannot invert lock order. The lock is released immediately before CPU staging.
    let t_layout = std::time::Instant::now();
    let (loaded, slot_ink) = {
        let mut atlas = shared_atlas.lock().unwrap_or_else(|e| e.into_inner());
        if cancel.load(Ordering::Acquire) {
            return None;
        }
        let family = glyph_engine::repo_family_id(atlas.font_atlas());
        let emoji = atlas.emoji_source().cloned();
        let loaded = match glyph_engine::repo::try_load_repo_from_prefetched_with_atlas(
            canon_dir,
            prefetched,
            &params,
            Strategy::Hyper,
            Some(home),
            glyph_layout::layout::GlyphArena::new(),
            None,
            atlas.font_atlas_mut(),
            family,
            emoji.as_deref().map(|s| s.index()),
        ) {
            Ok(l) => l,
            Err(err) => return Some(Err(err)),
        };
        let slot_ink = atlas.slot_ink_table();
        (loaded, slot_ink)
    };
    let layout_ms = t_layout.elapsed().as_secs_f64() * 1000.0;

    if cancel.load(Ordering::Acquire) {
        return None;
    }

    // Phase 3: CPU staging (cull segments, views, pick context) — zero locks held.
    let t_stage = std::time::Instant::now();
    let trie = Arc::clone(&loaded.trie);
    let staged = loaded.into_staged(None, &slot_ink);
    let stage_ms = t_stage.elapsed().as_secs_f64() * 1000.0;

    if cancel.load(Ordering::Acquire) {
        return None;
    }

    Some(Ok(StagedRepoPayload {
        staged,
        trie,
        source_files,
        source_bytes,
        dirs_visited,
        walk_ms,
        layout_ms,
        stage_ms,
    }))
}
