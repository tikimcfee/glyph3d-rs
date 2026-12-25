//! Provider pixel uploads, shared glyph-atlas lifecycle & text-render config synchronization,
//! and offscreen 3D provider rendering.

use std::time::Instant;

use crate::app::StageApp;
use crate::providers::HostProvider;

/// Whether a 3D repo scene is open among `providers`. Its text is laid out against the shared
/// glyph atlas's slot numbers, and replacing the atlas means loading it again.
fn repo_scene_open(
    providers: &std::collections::HashMap<glyph_wm::SurfaceId, HostProvider>,
) -> bool {
    providers
        .values()
        .any(|provider| matches!(provider, HostProvider::Scene3D(_)))
}

/// The least time between two replacements of the glyph atlas for its own sake (a rebuild of a
/// full one) while a 3D repo scene is open. Each has every open scene loaded again: in the
/// background, but it is a walk and a layout of the repository each time, and a scene that
/// fills the atlas by itself would have it happen at every rebuild for nothing.
pub(in crate::app) const ATLAS_REBUILD_UNDER_SCENE_EVERY: std::time::Duration =
    std::time::Duration::from_secs(60);

/// How many turns of the loop in a row Stage asks for a frame on the glyph atlas's behalf
/// without one being drawn (every output hidden or covered) before it stops asking. A due
/// rebuild runs at the start of a drawn frame, so asking on when no output is drawing would wake
/// the loop at the display's rate for nothing until a window is shown again. A frame drawn for
/// any reason starts the asking again.
pub(in crate::app) const ATLAS_TICKS_WITHOUT_FRAME: u32 = 120;

/// What follows a replaced glyph atlas: the parts of [`StageApp`] that hold slot numbers of
/// their own, and where to say what went wrong. Borrowed apart from the app so the GPU context
/// can come from it or from a test.
struct AtlasFollowers<'a> {
    world_field: &'a mut crate::app::world::WorldFieldHost,
    providers: &'a mut std::collections::HashMap<glyph_wm::SurfaceId, HostProvider>,
    diagnostics: &'a mut crate::metrics::StageDiagnostics,
    elapsed: f32,
}

/// Pending text-rendering config or full-atlas rebuild work discovered by
/// [`StageApp::text_render_sync_due`].
#[derive(Clone, Copy)]
struct TextRenderSyncPlan {
    want_bits: [u32; 3],
    family_changed: bool,
}

impl StageApp {
    pub(in crate::app) fn upload_provider_pixels(
        &mut self,
        override_gpu: Option<&glyph_gpu::gpu::GpuContext>,
    ) -> bool {
        let mut next_tex = self.next_texture_id;
        let mut uploaded = false;
        let mut child_synced_surfaces = Vec::new();
        let mut gpu_errors = Vec::new();
        {
            let (Some(gpu), Some(compositor)) =
                (override_gpu.or(self.gpu.as_ref()), self.compositor.as_mut())
            else {
                return false;
            };
            for (&sid, provider) in &mut self.providers {
                uploaded |= provider.upload_pixels_with_errors(gpu, compositor, &mut gpu_errors);
                if provider.sync_child_surfaces_with_errors(
                    gpu,
                    compositor,
                    &mut || {
                        let id = next_tex;
                        next_tex += 1;
                        id
                    },
                    &mut gpu_errors,
                ) {
                    uploaded = true;
                    child_synced_surfaces.push(sid);
                }
            }
        }
        for err in gpu_errors {
            self.diagnostics.record("warn", "dmabuf", err);
        }
        self.next_texture_id = next_tex;
        self.collect_retired_buffers();
        self.schedule_pending_gpu_releases();
        // Child surface uploads (Wayland popups/subsurfaces) do not always emit a toplevel
        // `SurfaceMessage::Commit`, so mark only the owning output if the window is shown.
        // Toplevel uploads flow through `poll_providers -> wm.commit_surface -> WmEffect::Damage`.
        for sid in child_synced_surfaces {
            self.mark_surface_output_if_shown(sid);
        }
        uploaded
    }

    /// Whether a full glyph atlas may be rebuilt at `now`: always with no repo scene open, and
    /// otherwise once [`ATLAS_REBUILD_UNDER_SCENE_EVERY`] has passed since the atlas was last
    /// replaced under one.
    fn atlas_rebuild_allowed(&self, now: Instant) -> bool {
        !repo_scene_open(&self.providers)
            || self.atlas_replaced_under_scene_at.is_none_or(|at| {
                now.saturating_duration_since(at) >= ATLAS_REBUILD_UNDER_SCENE_EVERY
            })
    }

    /// The settings [`Self::sync_text_render_config`] has to act on now, if it has anything to
    /// do: they changed, or a glyph atlas that ran out of room is due its rebuild.
    ///
    /// A full atlas is rebuilt by replacing it, exactly as a font weight change does, and the
    /// same things follow. One of them is loading every open repo scene again, which a scene
    /// does in the background ([`crate::providers::Scene3DProvider::reload_for_shared_atlas`]).
    /// With a scene open that is done at most once in [`ATLAS_REBUILD_UNDER_SCENE_EVERY`]; in
    /// between, the atlas stays full (what it held draws as ever, glyphs new to it wait), and
    /// the log says so once.
    fn text_render_sync_due(&mut self, now: Instant) -> Option<TextRenderSyncPlan> {
        let want_bits = [
            self.live_config.compose.text_gamma.to_bits(),
            self.live_config.compose.text_softness.to_bits(),
            self.live_config.compose.font_weight as u32,
        ];
        let due = self
            .compositor
            .as_ref()
            .is_some_and(|c| c.atlas_rebuild_due_at(now));
        let held = due && !self.atlas_rebuild_allowed(now);
        if held && !self.atlas_rebuild_held {
            log::warn!(
                "glyph atlas: full; with a 3D repo scene open it is rebuilt at most once in \
                 {} s (each rebuild loads the scene again), and glyphs new to it draw nothing \
                 until then",
                ATLAS_REBUILD_UNDER_SCENE_EVERY.as_secs()
            );
        }
        self.atlas_rebuild_held = held;
        let family_changed =
            self.last_font_family.as_deref() != Some(self.live_config.compose.font_family.as_str());
        (self.last_text_render_cfg != Some(want_bits) || family_changed || (due && !held))
            .then_some(TextRenderSyncPlan {
                want_bits,
                family_changed,
            })
    }

    /// Rebuilds a full glyph atlas at once, whatever is open, for a repo scene about to load:
    /// it resolves every glyph it shows while it loads, and a full atlas hands out none that
    /// are new, so the scene would come up blank. Returns whether the atlas was replaced.
    pub(in crate::app) fn rebuild_full_atlas_for_new_scene(
        &mut self,
        gpu_override: Option<&glyph_gpu::gpu::GpuContext>,
    ) -> bool {
        self.rebuild_full_atlas_for_new_scene_at(gpu_override, Instant::now())
    }

    pub(in crate::app) fn rebuild_full_atlas_for_new_scene_at(
        &mut self,
        gpu_override: Option<&glyph_gpu::gpu::GpuContext>,
        now: Instant,
    ) -> bool {
        let (Some(gpu), Some(compositor)) =
            (gpu_override.or(self.gpu.as_ref()), self.compositor.as_mut())
        else {
            return false;
        };
        if !compositor.rebuild_full_atlas_now_at(gpu, now) {
            return false;
        }
        Self::after_atlas_replaced(
            gpu,
            compositor,
            AtlasFollowers {
                world_field: &mut self.world_field,
                providers: &mut self.providers,
                diagnostics: &mut self.diagnostics,
                elapsed: self.start_time.elapsed().as_secs_f32(),
            },
        );
        // The scene about to open counts: if it fills the atlas itself, that is not rebuilt
        // again straight away.
        self.atlas_replaced_under_scene_at = Some(now);
        true
    }

    /// Whether frames should be kept coming for a glyph atlas rebuild that is due now
    /// ([`glyph_compose::StageCompositor::atlas_rebuild_pending`] and
    /// [`glyph_compose::StageCompositor::atlas_rebuild_due_at`]). Asked once each turn of the
    /// loop. Not while [`glyph_compose::ATLAS_REBUILD_MIN_INTERVAL`] or an open repo scene
    /// ([`ATLAS_REBUILD_UNDER_SCENE_EVERY`]) makes the rebuild wait
    /// ([`Self::atlas_rebuild_deadline`] wakes the loop via `ControlFlow::WaitUntil` when that
    /// cooldown ends without spinning at display refresh), and not once
    /// [`ATLAS_TICKS_WITHOUT_FRAME`] turns have asked without a frame being drawn.
    pub(in crate::app) fn atlas_rebuild_wants_frames(&mut self, now: Instant) -> bool {
        let Some(compositor) = self.compositor.as_ref() else {
            return false;
        };
        if !(compositor.atlas_rebuild_pending()
            && compositor.atlas_rebuild_due_at(now)
            && self.atlas_rebuild_allowed(now))
        {
            self.atlas_ticks_without_frame = 0;
            return false;
        }
        let syncs = compositor.glyph_syncs();
        if syncs == self.atlas_syncs_seen {
            self.atlas_ticks_without_frame = self.atlas_ticks_without_frame.saturating_add(1);
        } else {
            self.atlas_syncs_seen = syncs;
            self.atlas_ticks_without_frame = 0;
        }
        self.atlas_ticks_without_frame <= ATLAS_TICKS_WITHOUT_FRAME
    }

    /// When a pending rebuild ([`glyph_compose::StageCompositor::atlas_rebuild_pending`]) that is
    /// currently waiting on [`glyph_compose::ATLAS_REBUILD_MIN_INTERVAL`] or
    /// [`ATLAS_REBUILD_UNDER_SCENE_EVERY`] may go ahead, for the event loop to wake then via
    /// `ControlFlow::WaitUntil`: nothing else would draw a frame on a still screen. `None` when
    /// no rebuild is pending or when both cooldowns have elapsed (so it is due and allowed now).
    pub(in crate::app) fn atlas_rebuild_deadline(&self, now: Instant) -> Option<Instant> {
        let compositor = self.compositor.as_ref()?;
        if !compositor.atlas_rebuild_pending() {
            return None;
        }
        let comp_deadline = compositor.atlas_rebuild_deadline(now);
        let scene_deadline = (!self.atlas_rebuild_allowed(now))
            .then(|| {
                self.atlas_replaced_under_scene_at
                    .map(|at| at + ATLAS_REBUILD_UNDER_SCENE_EVERY)
            })
            .flatten();
        [comp_deadline, scene_deadline].into_iter().flatten().max()
    }

    /// Sync `live_config.compose` text rendering settings into `StageCompositor`, and rebuild
    /// its glyph atlas when that has run out of room ([`Self::text_render_sync_due`]).
    ///
    /// When the shared `FontAtlas` is replaced (a `font_weight` change, or a rebuild) via
    /// [`glyph_text::SharedGlyphAtlas::replace_font_atlas`] (which preserves the `"cousine"`
    /// sibling family for 3D scenes), invalidates `world_field` so `sync_live_world` rebuilds on
    /// this frame and reloads open `Scene3DProvider` (`+Repo`) windows against the fresh shared
    /// atlas so no 3D scene retains stale slot indices.
    pub(in crate::app) fn sync_text_render_config(&mut self) -> bool {
        self.sync_text_render_config_at(Instant::now())
    }

    pub(in crate::app) fn sync_text_render_config_at(&mut self, now: Instant) -> bool {
        let Some(plan) = self.text_render_sync_due(now) else {
            return false;
        };
        let rebuild = self.atlas_rebuild_allowed(now);
        let (Some(gpu), Some(compositor)) = (self.gpu.as_ref(), self.compositor.as_mut()) else {
            return false;
        };
        let reloaded = Self::sync_text_render_config_inner(
            gpu,
            compositor,
            &self.live_config.compose,
            plan.family_changed,
            rebuild,
            now,
            AtlasFollowers {
                world_field: &mut self.world_field,
                providers: &mut self.providers,
                diagnostics: &mut self.diagnostics,
                elapsed: self.start_time.elapsed().as_secs_f32(),
            },
        );
        self.note_text_render_sync(plan.want_bits, reloaded, now)
    }

    /// What [`Self::sync_text_render_config`] keeps of a sync it has done: the settings it
    /// applied, and when the atlas was replaced under an open repo scene (the scene is being
    /// loaded again, and the next rebuild waits its minute). Returns `reloaded`.
    fn note_text_render_sync(&mut self, want_bits: [u32; 3], reloaded: bool, now: Instant) -> bool {
        self.last_text_render_cfg = Some(want_bits);
        self.last_font_family = Some(self.live_config.compose.font_family.clone());
        if reloaded && repo_scene_open(&self.providers) {
            self.atlas_replaced_under_scene_at = Some(now);
        }
        reloaded
    }

    #[cfg(test)]
    pub(in crate::app) fn sync_text_render_config_with_gpu(
        &mut self,
        gpu: &glyph_gpu::gpu::GpuContext,
    ) -> bool {
        self.sync_text_render_config_with_gpu_at(gpu, Instant::now())
    }

    #[cfg(test)]
    pub(in crate::app) fn sync_text_render_config_with_gpu_at(
        &mut self,
        gpu: &glyph_gpu::gpu::GpuContext,
        now: Instant,
    ) -> bool {
        let Some(plan) = self.text_render_sync_due(now) else {
            return false;
        };
        let rebuild = self.atlas_rebuild_allowed(now);
        let Some(compositor) = self.compositor.as_mut() else {
            return false;
        };
        let reloaded = Self::sync_text_render_config_inner(
            gpu,
            compositor,
            &self.live_config.compose,
            plan.family_changed,
            rebuild,
            now,
            AtlasFollowers {
                world_field: &mut self.world_field,
                providers: &mut self.providers,
                diagnostics: &mut self.diagnostics,
                elapsed: self.start_time.elapsed().as_secs_f32(),
            },
        );
        self.note_text_render_sync(plan.want_bits, reloaded, now)
    }

    fn sync_text_render_config_inner(
        gpu: &glyph_gpu::gpu::GpuContext,
        compositor: &mut glyph_compose::StageCompositor,
        compose_cfg: &crate::live_config::ComposeConfig,
        apply_family: bool,
        rebuild_full_atlas: bool,
        now: Instant,
        followers: AtlasFollowers<'_>,
    ) -> bool {
        let cfg = glyph_compose::batch::TextRenderConfig {
            gamma: compose_cfg.text_gamma,
            softness: compose_cfg.text_softness,
            font_weight: compose_cfg.font_weight,
        };
        let gen_before = compositor
            .shared_atlas()
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .generation();
        let wanted_family = compose_cfg.font_family.trim().to_ascii_lowercase();
        let family_changed =
            apply_family && !wanted_family.is_empty() && compositor.set_font_family(&wanted_family);
        compositor.set_text_render_config(gpu, cfg);
        // A full atlas that is due its rebuild gets it here, where what follows a replaced
        // atlas follows it (`text_render_sync_due` has when it must wait).
        if rebuild_full_atlas {
            compositor.rebuild_full_atlas_at(gpu, now);
        }
        let gen_after = compositor
            .shared_atlas()
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .generation();
        if gen_after == gen_before {
            if family_changed {
                if let Some(fresh_aspect) = compositor.font().map(|f| f.aspect) {
                    for provider in followers.providers.values_mut() {
                        if let HostProvider::Terminal(term) = provider {
                            term.set_font_aspect(fresh_aspect);
                        }
                    }
                }
            }
            return false;
        }
        Self::after_atlas_replaced(gpu, compositor, followers);
        true
    }

    /// What follows the shared glyph atlas being replaced (a font weight change, or a rebuild
    /// of a full one): every slot number handed out before is void, so the world field is
    /// built again on this frame and each open repo scene is loaded again against the fresh
    /// atlas, in the background.
    fn after_atlas_replaced(
        gpu: &glyph_gpu::gpu::GpuContext,
        compositor: &mut glyph_compose::StageCompositor,
        followers: AtlasFollowers<'_>,
    ) {
        let AtlasFollowers {
            world_field,
            providers,
            diagnostics,
            elapsed,
        } = followers;
        world_field.invalidate_for_atlas_reload();
        let fresh_aspect = compositor.font().map(|f| f.aspect);
        let mut reload_errors = Vec::new();
        for provider in providers.values_mut() {
            match provider {
                HostProvider::Scene3D(scene3d) => {
                    match scene3d.reload_for_shared_atlas(gpu, compositor) {
                        Ok(()) => {
                            let _ = scene3d.render_if_needed(gpu, compositor, elapsed);
                        }
                        Err(err) => {
                            reload_errors.push(format!(
                                "3D repo '{}' reload after the glyph atlas was replaced failed: {err}",
                                scene3d.repo_dir().display()
                            ));
                        }
                    }
                }
                HostProvider::Terminal(term) => {
                    if let Some(aspect) = fresh_aspect {
                        term.set_font_aspect(aspect);
                    }
                }
                _ => {}
            }
        }
        for err in reload_errors {
            diagnostics.record("warn", "repo", err);
        }
    }

    pub(in crate::app) fn render_offscreen_providers(&mut self, now: Instant) -> bool {
        // Avoid accumulating unresolved `GpuProfiler` timestamp queries when every output is
        // minimized (`0x0`) or occluded and `render_output` skips presenting (`end_frame()`).
        if !self.screens.any_renderable_output() {
            return false;
        }
        let atlas_reloaded = self.sync_text_render_config_at(now);
        if atlas_reloaded {
            self.screens.mark_redraw_all();
        }
        let elapsed = self.start_time.elapsed().as_secs_f32();
        let mut candidate_surfaces = Vec::new();
        for &sid in self.providers.keys() {
            if let Some(out_id) = self.shown_output_of_surface(sid) {
                if self.screens.is_output_renderable(out_id) {
                    candidate_surfaces.push((sid, out_id));
                }
            }
        }
        let mut rendered_outputs = Vec::new();
        if let (Some(gpu), Some(compositor)) = (self.gpu.as_ref(), self.compositor.as_mut()) {
            for (sid, out_id) in candidate_surfaces {
                if let Some(provider) = self.providers.get_mut(&sid) {
                    if provider.render_offscreen(gpu, compositor, elapsed)
                        && !rendered_outputs.contains(&out_id)
                    {
                        rendered_outputs.push(out_id);
                    }
                }
            }
        }
        let rendered_any = !rendered_outputs.is_empty();
        for out_id in rendered_outputs {
            self.screens.mark_redraw(out_id);
        }
        atlas_reloaded || rendered_any
    }
}
