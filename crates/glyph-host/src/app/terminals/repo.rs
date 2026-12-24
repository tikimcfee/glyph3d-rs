//! Asynchronous 3D Repo scene opening, completion draining, atlas-reload resilience, and error
//! notice classification.

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Instant;

use glyph_gpu::gpu::GpuContext;
use glyph_wm::{SurfaceId, WindowId, WmAction};

use crate::app::{Scene3DProvider, StageApp};
use crate::providers::repo_scene::{validate_stage_repo_path, STAGE_REPO_WALK_LIMITS};
use crate::providers::HostProvider;

/// Compact dock/HUD notice pill label for a 3D Repo open error.
pub(in crate::app) fn repo_error_notice_label(err: &str) -> &'static str {
    let lower = err.to_ascii_lowercase();
    if lower.contains("home directory") {
        "REPO ERR: home dir"
    } else if lower.contains("filesystem root") {
        "REPO ERR: root dir"
    } else if lower.contains("preflight limit")
        || lower.contains("refused:")
        || lower.contains("budget")
    {
        "REPO ERR: too large"
    } else if lower.contains("not a directory") {
        "REPO ERR: bad path"
    } else if lower.contains("atlas") || lower.contains("emoji") {
        "REPO ERR: no atlas"
    } else {
        "REPO ERR"
    }
}

impl StageApp {
    pub(in crate::app) fn spawn_repo_scene(
        &mut self,
        dir: PathBuf,
        title: Option<String>,
    ) -> Result<(WindowId, SurfaceId), String> {
        self.spawn_repo_scene_inner(
            None,
            dir,
            title,
            STAGE_REPO_WALK_LIMITS,
            #[cfg(test)]
            None,
        )
    }

    #[cfg(test)]
    pub(in crate::app) fn spawn_repo_scene_with_gpu(
        &mut self,
        gpu: &GpuContext,
        dir: PathBuf,
        title: Option<String>,
        limits: glyph_engine::RepoWalkLimits,
        on_stage: Option<crate::providers::repo_scene::RepoLoadStageHook>,
    ) -> Result<(WindowId, SurfaceId), String> {
        self.spawn_repo_scene_inner(Some(gpu), dir, title, limits, on_stage)
    }

    fn spawn_repo_scene_inner(
        &mut self,
        gpu_override: Option<&GpuContext>,
        dir: PathBuf,
        title: Option<String>,
        limits: glyph_engine::RepoWalkLimits,
        #[cfg(test)] on_stage: Option<crate::providers::repo_scene::RepoLoadStageHook>,
    ) -> Result<(WindowId, SurfaceId), String> {
        tracing::info!(
            target: "glyph_host::repo",
            dir = %dir.display(),
            "opening 3D repo scene (async)"
        );
        // Synchronous cheap O(1) path-policy guard: rejects non-directories, `/`, and `$HOME`
        // immediately before allocating a window or spawning any background worker.
        let canon_dir = match validate_stage_repo_path(&dir) {
            Ok(canon) => canon,
            Err(err) => {
                tracing::error!(
                    target: "glyph_host::repo",
                    dir = %dir.display(),
                    error = %err,
                    "failed opening 3D repo scene"
                );
                let label = repo_error_notice_label(&err);
                self.record_diagnostic_error(
                    "repo",
                    label,
                    format!("open 3D repo '{}': {err}", dir.display()),
                );
                return Err(err);
            }
        };

        let (home, max_dim, shared_pipelines, shared_atlas) = match (|| -> Result<_, String> {
            let gpu = gpu_override
                .or(self.gpu.as_ref())
                .ok_or_else(|| "GPU context not initialized".to_owned())?;
            let compositor = self
                .compositor
                .as_ref()
                .ok_or_else(|| "StageCompositor not initialized".to_owned())?;
            Ok((
                glyph_gpu::budget::SlotHome::of(gpu),
                gpu.device.limits().max_texture_dimension_2d,
                Arc::clone(compositor.shared_pipelines()),
                Arc::clone(compositor.shared_atlas()),
            ))
        })() {
            Ok(handles) => handles,
            Err(err) => {
                tracing::error!(
                    target: "glyph_host::repo",
                    dir = %dir.display(),
                    error = %err,
                    "failed opening 3D repo scene"
                );
                let label = repo_error_notice_label(&err);
                self.record_diagnostic_error(
                    "repo",
                    label,
                    format!("open 3D repo '{}': {err}", dir.display()),
                );
                return Err(err);
            }
        };

        // The scene resolves every glyph it shows as it loads: a full atlas gets its room back
        // first.
        self.rebuild_full_atlas_for_new_scene(gpu_override);

        let sid = self.alloc_surface_id();
        let tex_id = self.alloc_texture_id();
        let scale_factor = self
            .wm
            .seat
            .active_output
            .and_then(|o| self.screens.get(o))
            .map_or(1.0, |s| s.scale_factor);

        let mut provider = Scene3DProvider::new_loading(
            sid,
            tex_id,
            dir.clone(),
            canon_dir.clone(),
            title,
            (800, 600),
            max_dim,
            shared_pipelines,
            shared_atlas,
            limits,
            self.repo_load_tx.clone(),
            self.make_wake_fn(),
        );
        #[cfg(test)]
        if let Some(hook) = on_stage {
            provider.set_test_load_stage_hook(hook);
        }
        provider.set_scale_factor(scale_factor);
        let loading_label = glyph_port::SurfaceProvider::meta(&provider).title.clone();

        if let Some((win_id, sid)) =
            self.register_provider_window(HostProvider::Scene3D(Box::new(provider)), None)
        {
            if let Some(HostProvider::Scene3D(scene3d)) = self.providers.get(&sid) {
                scene3d.start_async_load(home);
            }
            tracing::info!(
                target: "glyph_host::repo",
                dir = %canon_dir.display(),
                window_id = win_id.0,
                surface_id = sid.0,
                "spawned background 3D repo loader"
            );
            self.record_diagnostic_notice(
                "info",
                "repo",
                &loading_label,
                format!(
                    "loading 3D repo '{}' (window {})",
                    canon_dir.display(),
                    win_id.0
                ),
                [0.24, 0.78, 0.96, 1.0],
            );
            Ok((win_id, sid))
        } else {
            let err = "no active workspace available to host 3D Repo window".to_owned();
            tracing::error!(
                target: "glyph_host::repo",
                dir = %dir.display(),
                error = %err,
                "failed registering 3D repo window"
            );
            self.record_diagnostic_error("repo", "REPO ERR", &err);
            Err(err)
        }
    }

    /// Drain completed background `+Repo` loads on the UI thread: attaches finished 3D scenes
    /// smoothly to their windows, closes failed loading windows with exact diagnostics, and
    /// drops results for windows that were closed mid-load.
    pub(in crate::app) fn drain_pending_repo_loads(&mut self) -> bool {
        self.drain_pending_repo_loads_inner(None)
    }

    #[cfg(test)]
    pub(in crate::app) fn drain_pending_repo_loads_with_gpu(&mut self, gpu: &GpuContext) -> bool {
        self.drain_pending_repo_loads_inner(Some(gpu))
    }

    fn drain_pending_repo_loads_inner(&mut self, gpu_override: Option<&GpuContext>) -> bool {
        let mut completions = Vec::new();
        while let Ok(done) = self.repo_load_rx.try_recv() {
            completions.push(done);
        }
        if completions.is_empty() {
            return false;
        }
        let mut any_changed = false;
        for done in completions {
            let is_matching_active = matches!(
                self.providers.get(&done.surface_id),
                Some(HostProvider::Scene3D(scene3d)) if scene3d.matches_active_load(done.load_id)
            );
            if !is_matching_active {
                // Window closed mid-load or superseded by an atlas reload; drop staged data cleanly.
                continue;
            }
            match done.result {
                Ok(payload) => {
                    let source_files = payload.source_files;
                    let source_bytes = payload.source_bytes;
                    let dirs_visited = payload.dirs_visited;
                    let walk_ms = payload.walk_ms;
                    let layout_ms = payload.layout_ms;
                    let stage_ms = payload.stage_ms;
                    let gpu_t0 = Instant::now();
                    let finish_res = (|| {
                        let gpu = gpu_override
                            .or(self.gpu.as_ref())
                            .ok_or_else(|| "GPU context not initialized".to_owned())?;
                        let compositor = self
                            .compositor
                            .as_mut()
                            .ok_or_else(|| "StageCompositor not initialized".to_owned())?;
                        let Some(HostProvider::Scene3D(scene3d)) =
                            self.providers.get_mut(&done.surface_id)
                        else {
                            return Ok(None);
                        };
                        Ok(scene3d.finish_async_load(gpu, compositor, done.load_id, payload))
                    })();
                    match finish_res {
                        Ok(Some(ready_title)) => {
                            let gpu_ms = gpu_t0.elapsed().as_secs_f64() * 1000.0;
                            let win_id = self.wm.surface_window.get(&done.surface_id).copied();
                            let title_changed = win_id
                                .and_then(|wid| self.wm.windows.get(&wid))
                                .is_some_and(|w| w.title != ready_title);
                            self.set_window_title(done.surface_id, ready_title);
                            tracing::info!(
                                target: "glyph_host::repo",
                                dir = %done.repo_dir.display(),
                                window_id = win_id.map(|w| w.0),
                                surface_id = done.surface_id.0,
                                source_files,
                                source_bytes,
                                dirs_visited,
                                walk_ms,
                                layout_ms,
                                stage_ms,
                                gpu_ms,
                                "opened 3D repo scene"
                            );
                            self.diagnostics.record(
                                "info",
                                "repo",
                                format!(
                                    "opened 3D repo '{}' ({source_files} files, walk {:.0} ms, layout {:.0} ms, gpu {:.0} ms)",
                                    done.repo_dir.display(),
                                    walk_ms,
                                    layout_ms,
                                    gpu_ms,
                                ),
                            );
                            let cleared_notice = self
                                .diagnostics
                                .notice()
                                .is_some_and(|(label, _)| label.starts_with("Loading "))
                                && self.diagnostics.clear_notice();
                            if cleared_notice {
                                self.screens.mark_redraw_all();
                            } else {
                                self.mark_surface_output_if_shown(done.surface_id);
                                if title_changed {
                                    if let Some(wid) = win_id {
                                        self.mark_outputs_for_window_meta(
                                            wid,
                                            done.surface_id,
                                            true,
                                            false,
                                            false,
                                        );
                                    }
                                }
                            }
                            any_changed = true;
                        }
                        Ok(None) => {}
                        Err(err) => {
                            self.fail_pending_repo_load(done.surface_id, &done.repo_dir, err);
                            any_changed = true;
                        }
                    }
                }
                Err(err) => {
                    self.fail_pending_repo_load(done.surface_id, &done.repo_dir, err);
                    any_changed = true;
                }
            }
        }
        any_changed
    }

    fn fail_pending_repo_load(&mut self, sid: SurfaceId, repo_dir: &Path, err: String) {
        // A scene that was shown and is being loaded again (the glyph atlas was replaced)
        // keeps its window: it still has the picture the scene last drew, and the next
        // replacement tries the load again. Closing it would take away a window a person had
        // open because of something a program printed.
        let mut keeps_its_window = false;
        if let Some(HostProvider::Scene3D(scene3d)) = self.providers.get_mut(&sid) {
            scene3d.cancel_pending_load();
            keeps_its_window = scene3d.shows_its_last_picture();
        }
        if keeps_its_window {
            tracing::error!(
                target: "glyph_host::repo",
                dir = %repo_dir.display(),
                error = %err,
                "failed loading 3D repo scene again; its window keeps the last picture"
            );
            let label = repo_error_notice_label(&err);
            self.record_diagnostic_error(
                "repo",
                label,
                format!(
                    "load 3D repo '{}' again: {err}; its window keeps the last picture",
                    repo_dir.display()
                ),
            );
            return;
        }
        if let Some(&win_id) = self.wm.surface_window.get(&sid) {
            self.wm.dispatch(WmAction::CloseWindow(win_id));
        }
        tracing::error!(
            target: "glyph_host::repo",
            dir = %repo_dir.display(),
            error = %err,
            "failed opening 3D repo scene"
        );
        let label = repo_error_notice_label(&err);
        self.record_diagnostic_error(
            "repo",
            label,
            format!("open 3D repo '{}': {err}", repo_dir.display()),
        );
    }
}
