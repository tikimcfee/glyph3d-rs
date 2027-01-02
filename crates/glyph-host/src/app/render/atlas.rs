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
                let mut alloc_tex = || {
                    let id = next_tex;
                    next_tex += 1;
                    id
                };
                let (main_up, ov_up) = provider.upload_pixels_with_errors(
                    gpu,
                    compositor,
                    &mut alloc_tex,
                    &mut gpu_errors,
                );
                uploaded |= main_up;
                if ov_up {
                    uploaded = true;
                    child_synced_surfaces.push(sid);
                }
                if provider.sync_child_surfaces_with_errors(
                    gpu,
                    compositor,
                    &mut alloc_tex,
                    &mut gpu_errors,
                ) {
                    uploaded = true;
                    if !child_synced_surfaces.contains(&sid) {
                        child_synced_surfaces.push(sid);
                    }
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
    /// [`glyph_gpu::SharedGlyphAtlas::replace_font_atlas`] (which preserves the `"cousine"`
    /// sibling family for 3D scenes), reloads open `Scene3DProvider` (`+Repo`) windows against
    /// the fresh shared atlas so no 3D scene retains stale slot indices.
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
    /// of a full one): every slot number handed out before is void, so each open repo scene is
    /// loaded again against the fresh atlas, in the background.
    fn after_atlas_replaced(
        gpu: &glyph_gpu::gpu::GpuContext,
        compositor: &mut glyph_compose::StageCompositor,
        followers: AtlasFollowers<'_>,
    ) {
        let AtlasFollowers {
            providers,
            diagnostics,
            elapsed,
        } = followers;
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

#[cfg(test)]
mod tests {
    use std::sync::Arc;
    use std::time::{Duration, Instant};

    use glyph_compose::{ComposeFrame, StageCompositor, WindowContent, WindowDraw};
    use glyph_wm::{Bounds3D, OutputId, SurfaceId, Transform3D, WindowId};
    use term_cells::Screen;

    use super::*;
    use crate::app::control::tests::test_app;
    use crate::app::tests::{draw_mark_stacks, fill_glyph_atlas, ScratchDir};
    use crate::providers::Scene3DProvider;
    use crate::screens::default_camera_for_viewport;

    /// A glyph atlas that has run out of room is the host's to rebuild. Rebuilding replaces
    /// the atlas as a font weight change does, so what follows a weight change follows it.
    /// With a repo scene open, which is loaded again each time, it happens at most once a
    /// minute.
    #[test]
    fn gpu_a_full_glyph_atlas_is_rebuilt_by_the_host_and_once_a_minute_under_a_repo_scene() {
        let gpu = glyph_gpu::gpu::test_device::context();
        let scratch = ScratchDir::new("full-atlas-host");
        let repo_dir = scratch.0.join("sample-repo");
        std::fs::create_dir_all(repo_dir.join("src")).expect("mkdir sample-repo/src");
        std::fs::write(
            repo_dir.join("src/lib.rs"),
            "pub fn add(a: i32, b: i32) -> i32 { a + b }\n",
        )
        .expect("write sample lib.rs");

        let compositor = StageCompositor::new(&gpu, wgpu::TextureFormat::Bgra8UnormSrgb);
        let shared_atlas = Arc::clone(compositor.shared_atlas());
        let shared_pipelines = Arc::clone(compositor.shared_pipelines());
        // A budget a few frames of new mark stacks fill, with room to spare for a small repo.
        shared_atlas
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .set_max_rows(64);
        let full = || {
            shared_atlas
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .is_full()
        };
        let generation = || {
            shared_atlas
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .generation()
        };

        let mut app = test_app(&scratch.0);
        app.shared_pipelines = Some(Arc::clone(&shared_pipelines));
        app.shared_atlas = Some(Arc::clone(&shared_atlas));
        app.compositor = Some(compositor);
        let mut now = Instant::now();
        let due = |app: &StageApp, at: Instant| {
            app.compositor
                .as_ref()
                .is_some_and(|c| c.atlas_rebuild_due_at(at))
        };
        // The settings as they stand are applied once, and replace nothing.
        assert!(!app.sync_text_render_config_with_gpu_at(&gpu, now));
        assert!(!app.atlas_rebuild_wants_frames(now));
        assert_eq!(app.atlas_rebuild_deadline(now), None);

        // Full, with no repo scene open: frames are asked for, and the next one rebuilds the
        // atlas.
        fill_glyph_atlas(&mut app, &gpu, 0);
        let before = generation();
        assert!(due(&app, now));
        assert_eq!(app.atlas_rebuild_deadline(now), None);
        assert!(app.atlas_rebuild_wants_frames(now));
        // Frames that are asked for and not drawn (every output hidden or covered) bring no
        // rebuild nearer. After a while they are no longer asked for, until one is drawn.
        for turn in 0..ATLAS_TICKS_WITHOUT_FRAME {
            assert!(app.atlas_rebuild_wants_frames(now), "turn {turn}");
        }
        assert!(
            !app.atlas_rebuild_wants_frames(now),
            "frames are asked for without end though none is drawn"
        );
        draw_mark_stacks(&mut app, &gpu, 0, 0);
        assert!(app.atlas_rebuild_wants_frames(now));
        assert!(
            app.sync_text_render_config_with_gpu_at(&gpu, now),
            "a full glyph atlas was not rebuilt"
        );
        let first_rebuilt_at = now;
        assert!(!full() && generation() > before);
        assert!(!app.atlas_rebuild_wants_frames(now));
        assert_eq!(app.atlas_rebuild_deadline(now), None);
        assert!(!app.sync_text_render_config_with_gpu_at(&gpu, now));

        // Past `ATLAS_REFILLED_AT_ONCE_SYNCS` (4) light frames so a refill is treated as pending
        // rather than an immediate screen-doesn't-fit refill.
        let fill_pending = |app: &mut StageApp, from: usize| {
            for _ in 0..4 {
                draw_mark_stacks(app, &gpu, 0, 0);
            }
            assert!(!full(), "a small repo and no stacks filled 64 rows");
            fill_glyph_atlas(app, &gpu, from);
            assert!(app
                .compositor
                .as_ref()
                .is_some_and(StageCompositor::atlas_rebuild_pending));
        };

        // Full again within `ATLAS_REBUILD_MIN_INTERVAL` (10 s), no repo scene open: must NOT
        // spin frames while cooling down; instead sleeps cleanly via `atlas_rebuild_deadline`
        // until the 10 s interval elapses.
        now = first_rebuilt_at + Duration::from_secs(1);
        fill_pending(&mut app, 50_000);
        assert!(!due(&app, now));
        assert!(
            !app.atlas_rebuild_wants_frames(now),
            "must not ask for frames during ATLAS_REBUILD_MIN_INTERVAL cooldown"
        );
        assert_eq!(
            app.atlas_rebuild_deadline(now),
            Some(first_rebuilt_at + glyph_compose::ATLAS_REBUILD_MIN_INTERVAL)
        );
        let almost_due =
            first_rebuilt_at + glyph_compose::ATLAS_REBUILD_MIN_INTERVAL - Duration::from_millis(1);
        assert!(!app.atlas_rebuild_wants_frames(almost_due));
        assert_eq!(
            app.atlas_rebuild_deadline(almost_due),
            Some(first_rebuilt_at + glyph_compose::ATLAS_REBUILD_MIN_INTERVAL)
        );
        assert!(!app.sync_text_render_config_with_gpu_at(&gpu, almost_due));
        // Exact 10 s elapsed: due, deadline cleared, wants frames, and rebuilds cleanly.
        now = first_rebuilt_at + glyph_compose::ATLAS_REBUILD_MIN_INTERVAL;
        assert!(due(&app, now));
        assert!(app.atlas_rebuild_wants_frames(now));
        assert_eq!(app.atlas_rebuild_deadline(now), None);
        let before = generation();
        assert!(app.sync_text_render_config_with_gpu_at(&gpu, now));
        assert!(!full() && generation() > before);

        // Full and due with a repo scene open: rebuilt as well, and the scene is told (it lays
        // itself out again). The app notes when.
        let repo = Scene3DProvider::open_repo(
            &gpu,
            app.compositor.as_mut().expect("the compositor"),
            SurfaceId(10),
            10,
            &repo_dir,
            Some("3D: sample-repo".to_owned()),
            (256, 192),
        )
        .expect("open a repo scene");
        app.providers
            .insert(SurfaceId(10), HostProvider::Scene3D(Box::new(repo)));
        now += glyph_compose::ATLAS_REBUILD_MIN_INTERVAL;
        fill_pending(&mut app, 100_000);
        assert!(due(&app, now));
        let before = generation();
        assert!(app.atlas_replaced_under_scene_at.is_none());
        assert!(app.atlas_rebuild_wants_frames(now));
        assert_eq!(app.atlas_rebuild_deadline(now), None);
        assert!(
            app.sync_text_render_config_with_gpu_at(&gpu, now),
            "a full atlas was left as it was under a repo scene"
        );
        assert!(!full() && generation() > before);
        let replaced_at = app
            .atlas_replaced_under_scene_at
            .expect("when the atlas was replaced under a scene");
        assert_eq!(replaced_at, now);

        // Full again while BOTH `ATLAS_REBUILD_MIN_INTERVAL` (10 s) and
        // `ATLAS_REBUILD_UNDER_SCENE_EVERY` (60 s) are active: waits without spinning, and the
        // deadline is the later of the two (the 60 s repo-scene deadline).
        now = replaced_at + Duration::from_secs(1);
        fill_pending(&mut app, 300_000);
        assert!(!due(&app, now));
        assert!(!app.atlas_rebuild_wants_frames(now));
        assert_eq!(
            app.atlas_rebuild_deadline(now),
            Some(replaced_at + ATLAS_REBUILD_UNDER_SCENE_EVERY)
        );

        // Past `ATLAS_REBUILD_MIN_INTERVAL` (due), still within the minute: it waits. Nobody is
        // asked to draw for it, and the loop is told when to wake.
        now = replaced_at + glyph_compose::ATLAS_REBUILD_MIN_INTERVAL;
        assert!(due(&app, now));
        let before = generation();
        assert!(
            !app.atlas_rebuild_wants_frames(now),
            "frames are asked for on behalf of a rebuild that has to wait"
        );
        assert_eq!(
            app.atlas_rebuild_deadline(now),
            Some(replaced_at + ATLAS_REBUILD_UNDER_SCENE_EVERY)
        );
        assert!(
            !app.sync_text_render_config_with_gpu_at(&gpu, now),
            "the atlas was rebuilt twice in a minute under an open repo scene"
        );
        assert!(full() && generation() == before);
        assert!(app.atlas_rebuild_held);
        // A setting changed while it waits: the setting is applied, and the atlas still waits.
        app.live_config.compose.text_gamma += 0.05;
        assert!(!app.sync_text_render_config_with_gpu_at(&gpu, now));
        assert!(full() && generation() == before);

        // The minute over: frames are asked for and it is rebuilt.
        now = replaced_at + ATLAS_REBUILD_UNDER_SCENE_EVERY;
        assert!(app.atlas_rebuild_wants_frames(now));
        assert_eq!(app.atlas_rebuild_deadline(now), None);
        assert!(app.sync_text_render_config_with_gpu_at(&gpu, now));
        assert!(!full() && generation() > before);
        assert!(!app.atlas_rebuild_held);
        let replaced_at_2 = app
            .atlas_replaced_under_scene_at
            .expect("when the atlas was replaced a second time under a scene");
        assert_eq!(replaced_at_2, now);

        // Waiting once more, and the scene is closed: rebuilt at the next frame, which is
        // asked for, whatever the minute clock says (once the 10 s interval has elapsed).
        now = replaced_at_2 + glyph_compose::ATLAS_REBUILD_MIN_INTERVAL;
        fill_pending(&mut app, 500_000);
        assert!(due(&app, now));
        let before = generation();
        assert!(!app.atlas_rebuild_wants_frames(now));
        assert!(!app.sync_text_render_config_with_gpu_at(&gpu, now));
        let Some(HostProvider::Scene3D(mut repo)) = app.providers.remove(&SurfaceId(10)) else {
            panic!("expected the repo scene");
        };
        repo.unregister_texture(app.compositor.as_mut().expect("the compositor"));
        drop(repo);
        assert!(app.atlas_rebuild_wants_frames(now));
        assert_eq!(app.atlas_rebuild_deadline(now), None);
        assert!(app.sync_text_render_config_with_gpu_at(&gpu, now));
        assert!(!full() && generation() > before);
        assert!(!app.atlas_rebuild_held);

        // A repo scene about to open has a full atlas rebuilt at once, due or not. An atlas with
        // room is left alone.
        assert!(!app.rebuild_full_atlas_for_new_scene_at(Some(&gpu), now));
        fill_glyph_atlas(&mut app, &gpu, 200_000);
        assert!(!due(&app, now));
        let before = generation();
        let asked_at = now;
        assert!(app.rebuild_full_atlas_for_new_scene_at(Some(&gpu), now));
        assert!(!full() && generation() > before);
        // The scene about to open counts as one the atlas was replaced under: should it fill
        // the atlas itself, the next rebuild waits its minute.
        assert!(app
            .atlas_replaced_under_scene_at
            .is_some_and(|at| at >= asked_at));
    }

    /// End-to-end `StageApp::tick_frame` check for a full glyph atlas during its
    /// `ATLAS_REBUILD_MIN_INTERVAL` (10 s) cooldown: sleeps at 0 Hz via `ControlFlow::WaitUntil`
    /// with zero redraws requested, wakes cleanly at the exact 10 s deadline to request a redraw,
    /// and still honors the `d74b8d96` (`ATLAS_TICKS_WITHOUT_FRAME`) cap when all outputs are
    /// occluded before settling to `ControlFlow::Wait`.
    #[test]
    fn gpu_full_atlas_cooldown_sleeps_with_wait_until_and_wakes_when_due() {
        use winit::event_loop::ControlFlow;

        let gpu = glyph_gpu::gpu::test_device::context();
        let scratch = ScratchDir::new("full-atlas-wait-until");
        let compositor = StageCompositor::new(&gpu, wgpu::TextureFormat::Bgra8UnormSrgb);
        let shared_atlas = Arc::clone(compositor.shared_atlas());
        let shared_pipelines = Arc::clone(compositor.shared_pipelines());
        shared_atlas
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .set_max_rows(64);

        let mut app = test_app(&scratch.0);
        app.live_config.anim.enabled = false;
        app.shared_pipelines = Some(shared_pipelines);
        app.shared_atlas = Some(Arc::clone(&shared_atlas));
        app.compositor = Some(compositor);
        let out_a = *app.wm.outputs.keys().next().expect("output A");
        app.screens.register_test_output(out_a, (1280, 800));
        app.drain_wm_effects();

        let mut now = Instant::now();
        let _ = app.tick_frame(now);
        now += Duration::from_millis(20);
        let _ = app.tick_frame(now);
        app.screens.clear_redraw(out_a);
        assert!(!app.sync_text_render_config_with_gpu_at(&gpu, now));

        // First fill & rebuild arms `last_atlas_rebuild_at = Some(rebuilt_at)`.
        fill_glyph_atlas(&mut app, &gpu, 0);
        assert!(app.sync_text_render_config_with_gpu_at(&gpu, now));
        let rebuilt_at = now;

        // Refill after 4 light frames (past `ATLAS_REFILLED_AT_ONCE_SYNCS`) inside the 10 s window.
        for _ in 0..4 {
            draw_mark_stacks(&mut app, &gpu, 0, 0);
        }
        now = rebuilt_at + Duration::from_secs(1);
        fill_glyph_atlas(&mut app, &gpu, 60_000);
        app.screens.clear_redraw(out_a);

        // During the 10 s cooldown, `tick_frame` sleeps cleanly to the exact 10 s deadline with
        // ZERO redraws requested and ZERO animation polling.
        let expected_deadline = rebuilt_at + glyph_compose::ATLAS_REBUILD_MIN_INTERVAL;
        let (flow, _) = app.tick_frame(now);
        assert_eq!(
            flow,
            ControlFlow::WaitUntil(expected_deadline),
            "full atlas during 10 s cooldown must sleep via WaitUntil(deadline), not spin"
        );
        assert!(!app.screens.needs_redraw(out_a));
        assert!(!app.prev_control_flow_poll);

        // 1 ms before 10 s: still sleeping to the exact deadline without redraws.
        let almost_due = expected_deadline - Duration::from_millis(1);
        let (flow, _) = app.tick_frame(almost_due);
        assert_eq!(flow, ControlFlow::WaitUntil(expected_deadline));
        assert!(!app.screens.needs_redraw(out_a));
        assert!(!app.prev_control_flow_poll);

        // At exact 10 s: wakes and marks output dirty so the due rebuild executes.
        now = expected_deadline;
        let (flow, _) = app.tick_frame(now);
        assert!(
            app.screens.needs_redraw(out_a),
            "output must be marked dirty once ATLAS_REBUILD_MIN_INTERVAL expires"
        );
        assert!(matches!(flow, ControlFlow::WaitUntil(d) if d > now));
        assert!(app.prev_control_flow_poll);

        // If every output is now occluded (`glyph_syncs()` stops moving), `d74b8d96` bounds the
        // due-rebuild frame requests to `ATLAS_TICKS_WITHOUT_FRAME` and settles back to `Wait`.
        app.on_output_occluded(out_a, true);
        let step = Duration::from_millis(20);
        for turn in 0..ATLAS_TICKS_WITHOUT_FRAME {
            now += step;
            let (flow, _) = app.tick_frame(now);
            assert!(
                matches!(flow, ControlFlow::WaitUntil(_)),
                "turn {turn} should still pace before hitting ATLAS_TICKS_WITHOUT_FRAME"
            );
            assert!(!app.screens.needs_redraw(out_a));
        }
        now += step;
        let (flow, _) = app.tick_frame(now);
        assert_eq!(
            flow,
            ControlFlow::Wait,
            "occluded outputs must settle to Wait once ATLAS_TICKS_WITHOUT_FRAME is exceeded"
        );
        assert!(!app.prev_control_flow_poll);

        // Un-occluding and running the frame's text-config sync rebuilds the atlas and settles
        // cleanly to 0 Hz `Wait`.
        app.on_output_occluded(out_a, false);
        assert!(app.sync_text_render_config_with_gpu_at(&gpu, now));
        app.screens.clear_redraw(out_a);
        now += step;
        let (flow, _) = app.tick_frame(now);
        assert_eq!(flow, ControlFlow::Wait);
        assert!(!app.screens.needs_redraw(out_a));
        assert!(!app.prev_control_flow_poll);
    }

    /// End-to-end GPU verification uniting `StageCompositor` and `Scene3DProvider` (`+Repo`)
    /// onto ONE `Arc<Mutex<DerivedPipelines>>` + ONE `Arc<Mutex<SharedGlyphAtlas>>`:
    /// - verifies exact `Arc::ptr_eq` across both;
    /// - verifies `"cousine"` is resolved for 3D scenes while Stage stays `"monaspace-neon"`;
    /// - measures combined `SharedGlyphAtlas::gpu_bytes()` (< 10 MiB vs ~1,110 MiB legacy);
    /// - verifies 0 B atlas re-upload (`generation()` unchanged) on `+Repo` close/reopen;
    /// - verifies live `set_text_render_config(font_weight)` reload via
    ///   `StageApp::sync_text_render_config` preserves `"cousine"`, camera pose, and `Arc::ptr_eq`.
    #[test]
    fn gpu_unified_shared_atlas_across_compositor_and_repo_scene() {
        let gpu = glyph_gpu::gpu::test_device::context();
        let scratch = ScratchDir::new("unified-shared-atlas");
        let repo_dir = scratch.0.join("sample-repo");
        std::fs::create_dir_all(repo_dir.join("src")).expect("mkdir sample-repo/src");
        std::fs::write(
            repo_dir.join("src/main.rs"),
            "fn main() {\n    let msg = \"Hello 世界 🔥😀❤️👍🏽\";\n    println!(\"{msg}\");\n}\n",
        )
        .expect("write sample main.rs");
        std::fs::write(
            repo_dir.join("src/lib.rs"),
            "pub fn add(a: i32, b: i32) -> i32 { a + b }\n",
        )
        .expect("write sample lib.rs");

        // 1. Boot StageCompositor on desktop swapchain format (Bgra8UnormSrgb).
        let mut compositor = StageCompositor::new(&gpu, wgpu::TextureFormat::Bgra8UnormSrgb);
        let shared_atlas = Arc::clone(compositor.shared_atlas());
        let shared_pipelines = Arc::clone(compositor.shared_pipelines());
        let boot_bytes = shared_atlas
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .gpu_bytes();
        {
            let guard = shared_atlas.lock().unwrap_or_else(|e| e.into_inner());
            let cousine = glyph_engine::repo_family_id(guard.font_atlas());
            let neon = guard
                .font_atlas()
                .family_id("monaspace-neon")
                .expect("monaspace-neon registered in Stage shared FontAtlas");
            assert_eq!(compositor.active_family(), Some(neon));
            assert_eq!(guard.font_atlas().family_id("cousine"), Some(cousine));
            assert_ne!(
                cousine, neon,
                "repos must resolve 'cousine' while Stage terminals stay on 'monaspace-neon'"
            );
        }

        // Warm StageCompositor with a terminal screen carrying ASCII + CJK + emojis.
        let mut term_screen = Screen::new(40, 6);
        let row_text = "Stage 世界 🔥😀❤️👍🏽👨‍👩‍👧";
        let mut col = 0usize;
        for (cluster, width) in glyph_ui::grapheme_clusters(row_text) {
            if width == 0 || col + width > 40 {
                continue;
            }
            let mut chars = cluster.chars();
            let first = chars.next().expect("non-empty cluster");
            let content = if chars.next().is_none() {
                first as u32
            } else {
                let idx = term_screen.clusters.len() as u32;
                term_screen.clusters.push(cluster.to_owned());
                term_cells::CLUSTER_BASE + idx
            };
            let style = term_screen.push_resolved_style(term_cells::rgb(0xee, 0xf2, 0xf7), 0, 0, 0);
            term_screen.row_mut(0)[col] = term_cells::Cell {
                content,
                style,
                width: width as u8,
                _pad: 0,
            };
            if width == 2 {
                term_screen.row_mut(0)[col + 1] = term_cells::Cell {
                    content: 0,
                    style,
                    width: 0,
                    _pad: 0,
                };
            }
            col += width;
        }
        term_screen.touch_row(0);
        let win_draw = WindowDraw {
            id: WindowId(1),
            transform: Transform3D::from_translation(glam::Vec3::new(0.0, 240.0, 0.0)),
            bounds: Bounds3D::flat(320.0, 200.0),
            clip: None,
            focused: true,
            urgent: false,
            floating: false,
            kill_arm_progress: 0.0,
            opacity: 1.0,
            title_bar: None,
            content: WindowContent::Terminal {
                screen: &term_screen,
                cell_size: (8.0, 16.0),
                cursor_visible: false,
                cursor_focused: false,
                selection: None,
            },
            overlays: &[],
            glyph_mode: None,
        };
        let compose_frame = ComposeFrame {
            output_id: OutputId(1),
            camera: default_camera_for_viewport((320.0, 240.0)),
            clear_color: [0.05, 0.06, 0.09, 1.0],
            windows: &[win_draw],
            hud_layers: &[],
            drag_hint: None,
            glyph_mode: None,
        };
        let rgba = compositor
            .try_render_to_rgba_scaled_with_bg(
                &gpu,
                320,
                240,
                1.0,
                &compose_frame,
                |_, _, _, _, _, _| false,
            )
            .expect("compositor offscreen render succeeds");
        assert_eq!(rgba.len(), 320 * 240 * 4);

        // 2. Open a live Scene3DProvider (+Repo window) sharing the exact same atlas & pipelines.
        let mut repo = Scene3DProvider::open_repo(
            &gpu,
            &mut compositor,
            SurfaceId(10),
            10,
            &repo_dir,
            Some("3D: sample-repo".to_owned()),
            (256, 192),
        )
        .expect("open shared Scene3DProvider");
        assert!(repo.render_if_needed(&gpu, &mut compositor, 0.0));
        assert!(Arc::ptr_eq(
            compositor.shared_atlas(),
            repo.shared_atlas().expect("repo bound to shared atlas")
        ));
        assert!(Arc::ptr_eq(
            compositor.shared_pipelines(),
            repo.shared_pipelines()
                .expect("repo bound to shared pipelines")
        ));

        // Measure combined shared atlas VRAM across StageCompositor + Scene3DProvider.
        let (combined_bytes, combined_gen, combined_slots) = {
            let guard = shared_atlas.lock().unwrap_or_else(|e| e.into_inner());
            (
                guard.gpu_bytes(),
                guard.generation(),
                guard.font_atlas().slot_count(),
            )
        };
        eprintln!(
            "MEASURED unified SharedGlyphAtlas: boot={boot_bytes} B ({:.2} KiB), combined(compositor+repo)={combined_bytes} B ({:.2} MiB), slots={combined_slots}, gen={combined_gen}",
            boot_bytes as f64 / 1024.0,
            combined_bytes as f64 / (1024.0 * 1024.0),
        );
        assert!(
            combined_bytes < 10 * 1024 * 1024,
            "combined SharedGlyphAtlas VRAM across compositor+repo must be < 10 MiB, got {combined_bytes} B"
        );

        // 3. Closing and reopening a +Repo window MUST perform 0 atlas re-uploads.
        repo.unregister_texture(&mut compositor);
        drop(repo);
        let mut repo2 = Scene3DProvider::open_repo(
            &gpu,
            &mut compositor,
            SurfaceId(11),
            11,
            &repo_dir,
            Some("3D: sample-repo-2".to_owned()),
            (256, 192),
        )
        .expect("reopen shared Scene3DProvider");
        assert!(repo2.render_if_needed(&gpu, &mut compositor, 0.064));
        assert!(Arc::ptr_eq(
            compositor.shared_atlas(),
            repo2.shared_atlas().expect("reopened repo shared atlas")
        ));
        let (after_reopen_bytes, after_reopen_gen) = {
            let guard = shared_atlas.lock().unwrap_or_else(|e| e.into_inner());
            (guard.gpu_bytes(), guard.generation())
        };
        assert_eq!(
            after_reopen_gen, combined_gen,
            "+Repo window reopen must trigger 0 atlas re-uploads"
        );
        assert_eq!(after_reopen_bytes, combined_bytes);

        // 4. Live `set_text_render_config(font_weight)` via `StageApp::sync_text_render_config`:
        //    replaces FontAtlas in place (preserving 'cousine' sibling family), reloads active
        //    Scene3DProvider preserving camera pose, and keeps exact Arc::ptr_eq across both.
        let custom_eye = [12.0, 34.0, 56.0];
        let custom_yaw = 0.4;
        let custom_pitch = -0.2;
        repo2.set_cam_pose(custom_eye, custom_yaw, custom_pitch);
        let mut app = test_app(&scratch.0);
        app.shared_pipelines = Some(Arc::clone(&shared_pipelines));
        app.shared_atlas = Some(Arc::clone(&shared_atlas));
        app.compositor = Some(compositor);
        app.providers
            .insert(SurfaceId(11), HostProvider::Scene3D(Box::new(repo2)));

        // Unchanged default config is a no-op.
        assert!(!app.sync_text_render_config_with_gpu(&gpu));

        // Bump font_weight from 520 -> 700 and sync.
        app.live_config.compose.font_weight = 700.0;
        assert!(
            app.sync_text_render_config_with_gpu(&gpu),
            "font_weight change must reload shared atlas and refresh 3D scenes"
        );
        let gen_after_reload = shared_atlas
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .generation();
        assert!(
            gen_after_reload > combined_gen,
            "replace_font_atlas + reloaded repo sync must advance SharedGlyphAtlas::generation() ({gen_after_reload} vs {combined_gen})"
        );
        // 'cousine' sibling family must still be registered after live weight reload.
        {
            let guard = shared_atlas.lock().unwrap_or_else(|e| e.into_inner());
            assert!(
                guard.font_atlas().family_id("cousine").is_some(),
                "'cousine' sibling family must survive set_text_render_config(font_weight)"
            );
        }

        // Scene3DProvider reloaded onto the exact same shared atlas and preserved camera pose.
        let HostProvider::Scene3D(reloaded_repo) = app
            .providers
            .get(&SurfaceId(11))
            .expect("repo provider still registered")
        else {
            panic!("expected Scene3D provider");
        };
        assert!(Arc::ptr_eq(
            &shared_atlas,
            reloaded_repo
                .shared_atlas()
                .expect("reloaded repo shared atlas")
        ));
        assert!(Arc::ptr_eq(
            &shared_pipelines,
            reloaded_repo
                .shared_pipelines()
                .expect("reloaded repo shared pipelines")
        ));
        let (eye, yaw, pitch) = reloaded_repo.cam_pose().expect("reloaded repo cam_pose");
        assert_eq!(eye, custom_eye);
        assert!((yaw - custom_yaw).abs() < 1e-5);
        assert!((pitch - custom_pitch).abs() < 1e-5);

        let after_reload_bytes = shared_atlas
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .gpu_bytes();
        assert!(
            after_reload_bytes < 10 * 1024 * 1024,
            "VRAM after live font_weight reload must stay < 10 MiB, got {after_reload_bytes} B"
        );
        // Repeated sync with same weight is a no-op.
        assert!(!app.sync_text_render_config_with_gpu(&gpu));
    }
}
