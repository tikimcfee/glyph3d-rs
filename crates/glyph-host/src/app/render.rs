//! Drawing a frame: provider pixel uploads, per-output window preparation, render and
//! capture.

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Instant;

use glyph_compose::{
    CellSelection, ComposeFrame, HudLayerDraw, StageTarget, SurfaceOverlay, WindowContent,
    WindowDraw,
};
use glyph_ui::{TitleBarModel, UiDrawList};
use glyph_wm::{CameraProjection, OutputId, WindowId, WorkspaceId};
use term_cells::Screen;

use super::links::rgba_f32_to_u32;
use super::templates::consume_probe_redraw_gate;
use super::terminals::local_terminal_badge;
use super::StageApp;
use crate::input::HudHitRegion;
use crate::live_config::reject_symlink_leaf;
use crate::metrics::FramePhases;
use crate::providers::HostProvider;
use crate::screens::default_camera_for_viewport;

pub(super) fn verify_capture_target_path(path: &Path) -> Result<(), String> {
    if path.as_os_str().is_empty() {
        return Err("capture path cannot be empty".to_owned());
    }
    let Some(base_name) = path.file_name().and_then(|n| n.to_str()) else {
        return Err(format!("invalid capture path {}", path.display()));
    };
    if base_name.is_empty() {
        return Err(format!("invalid capture path {}", path.display()));
    }
    if let Some(parent) = path.parent().filter(|p| !p.as_os_str().is_empty()) {
        local_sock::ensure_trusted_output_parent(parent, "capture")?;
    }
    reject_symlink_leaf(path, "capture")
}

pub(super) fn write_png_atomic(
    path: &Path,
    width: u32,
    height: u32,
    rgba: Vec<u8>,
) -> Result<u64, String> {
    verify_capture_target_path(path)?;
    let img = image::RgbaImage::from_raw(width, height, rgba)
        .ok_or_else(|| format!("RGBA readback size mismatch for {width}x{height}"))?;
    let mut encoded = std::io::Cursor::new(Vec::new());
    img.write_to(&mut encoded, image::ImageFormat::Png)
        .map_err(|e| format!("PNG encode failed: {e}"))?;
    let bytes = encoded.into_inner();
    local_sock::write_atomic(path, &bytes)
        .map_err(|e| format!("failed writing capture {}: {e}", path.display()))?;
    Ok(bytes.len() as u64)
}

pub(super) struct PreparedWindow {
    pub(super) id: WindowId,
    pub(super) transform: glyph_wm::Transform3D,
    pub(super) bounds: glyph_wm::Bounds3D,
    pub(super) clip: Option<glyph_wm::ClipBox>,
    pub(super) focused: bool,
    pub(super) urgent: bool,
    pub(super) kill_arm_progress: f32,
    pub(super) fullscreen: bool,
    pub(super) opacity: f32,
    pub(super) title_bar: UiDrawList,
    pub(super) screen: Option<(Arc<Screen>, (f32, f32))>,
    pub(super) selection: Option<CellSelection>,
    pub(super) texture: Option<glyph_port::ExternalTextureDesc>,
    pub(super) src_rect: Option<[f32; 4]>,
    pub(super) overlays: Vec<SurfaceOverlay>,
    pub(super) label: String,
}

impl StageApp {
    pub(super) fn upload_provider_pixels(&mut self) -> bool {
        let (Some(gpu), Some(compositor)) = (self.gpu.as_ref(), self.compositor.as_mut()) else {
            return false;
        };
        let mut next_tex = self.next_texture_id;
        let mut uploaded = false;
        let mut gpu_errors = Vec::new();
        for provider in self.providers.values_mut() {
            uploaded |= provider.upload_pixels_with_errors(gpu, compositor, &mut gpu_errors);
            uploaded |= provider.sync_child_surfaces_with_errors(
                gpu,
                compositor,
                &mut || {
                    let id = next_tex;
                    next_tex += 1;
                    id
                },
                &mut gpu_errors,
            );
        }
        for err in gpu_errors {
            self.diagnostics.record("warn", "dmabuf", err);
        }
        self.next_texture_id = next_tex;
        self.collect_retired_buffers();
        self.schedule_pending_gpu_releases();
        uploaded
    }

    pub(super) fn render_offscreen_providers(&mut self) -> bool {
        // Avoid accumulating unresolved `GpuProfiler` timestamp queries on minimized 0x0 windows
        // where `render_output` skips presenting and never calls `end_frame()`.
        let any_visible_output = self.screens.output_ids().into_iter().any(|out_id| {
            self.screens.get(out_id).is_some_and(|s| {
                let sz = s.window.inner_size();
                sz.width > 0 && sz.height > 0
            })
        });
        if !any_visible_output {
            return false;
        }
        let (Some(gpu), Some(compositor)) = (self.gpu.as_ref(), self.compositor.as_mut()) else {
            return false;
        };
        let elapsed = self.start_time.elapsed().as_secs_f32();
        let mut rendered_any = false;
        for provider in self.providers.values_mut() {
            if provider.render_offscreen(gpu, compositor, elapsed) {
                rendered_any = true;
            }
        }
        rendered_any
    }

    pub(super) fn capture_output_png(
        &mut self,
        output_id: Option<OutputId>,
        path_str: &str,
    ) -> Result<serde_json::Value, String> {
        let target_out = output_id
            .or(self.wm.seat.active_output)
            .or_else(|| self.screens.output_ids().first().copied())
            .ok_or_else(|| "no active output available for capture".to_owned())?;
        // Validate output and GPU readiness BEFORE creating any parent directories on disk.
        let (width, height, scale_factor, camera) = {
            let Some(out) = self.wm.outputs.get(&target_out) else {
                return Err(format!("unknown output {}", target_out.0));
            };
            if let Some(scr) = self.screens.get(target_out) {
                let (pw, ph) = scr.physical_size();
                (pw.max(1), ph.max(1), scr.scale_factor.max(0.5), scr.camera)
            } else {
                let sf = out.scale_factor.max(0.5);
                (
                    (out.logical_size.0 * sf).round().max(1.0) as u32,
                    (out.logical_size.1 * sf).round().max(1.0) as u32,
                    sf,
                    default_camera_for_viewport(out.logical_size),
                )
            }
        };
        if self.gpu.is_none() || self.compositor.is_none() {
            return Err("GPU compositor not initialized".to_owned());
        }

        let path = PathBuf::from(path_str);
        verify_capture_target_path(&path)?;

        let built_huds = self.build_hud_for_output(target_out);
        let prepared = self.prepare_output_windows(target_out);
        let drag_hint = self.drag.drag_hint_for_output(target_out, &self.wm);
        let clear_color = self.live_config.compose.clear_color;

        let window_draws = Self::build_window_draws(&prepared, self.live_config.theme.bg_panel.0);
        let hud_draws: Vec<HudLayerDraw<'_>> = built_huds
            .iter()
            .map(|(layer_id, rect, dl)| HudLayerDraw {
                layer_id: *layer_id,
                rect: *rect,
                draw_list: dl,
            })
            .collect();
        let compose_frame = ComposeFrame {
            output_id: target_out,
            camera,
            clear_color,
            windows: &window_draws,
            hud_layers: &hud_draws,
            drag_hint,
            glyph_mode: None,
        };
        let (Some(gpu), Some(compositor)) = (self.gpu.as_ref(), self.compositor.as_mut()) else {
            return Err("GPU compositor not initialized".to_owned());
        };
        compositor.set_text_render_config(
            gpu,
            glyph_compose::batch::TextRenderConfig {
                gamma: self.live_config.compose.text_gamma,
                softness: self.live_config.compose.text_softness,
                font_weight: self.live_config.compose.font_weight,
            },
        );
        let rgba = compositor.try_render_to_rgba_scaled(
            gpu,
            width,
            height,
            scale_factor,
            &compose_frame,
        )?;
        let bytes = write_png_atomic(&path, width, height, rgba)?;
        Ok(serde_json::json!({
            "output_id": target_out.0,
            "path": path.display().to_string(),
            "width": width,
            "height": height,
            "scale_factor": scale_factor,
            "bytes": bytes,
        }))
    }

    pub(super) fn prepare_output_windows(&mut self, output_id: OutputId) -> Vec<PreparedWindow> {
        let Some(out) = self.wm.outputs.get(&output_id) else {
            return Vec::new();
        };
        let ws_ids: Vec<WorkspaceId> =
            if out.overview || self.wm.projection == CameraProjection::Perspective {
                out.workspaces.clone()
            } else {
                vec![out.active_workspace]
            };

        let now = Instant::now();
        let mut prepared = Vec::new();
        for ws_id in ws_ids {
            let Some(ws) = self.wm.workspaces.get(&ws_id) else {
                continue;
            };
            for win_id in ws
                .layout
                .windows()
                .into_iter()
                .chain(ws.floating.iter().copied())
            {
                let Some(win) = self.wm.windows.get(&win_id) else {
                    continue;
                };
                if !win.visible {
                    continue;
                }
                let tabs: Vec<(u64, String, bool)> = self
                    .wm
                    .tab_siblings(win.id)
                    .into_iter()
                    .filter_map(|tid| {
                        let tw = self.wm.windows.get(&tid)?;
                        Some((tid.0, tw.title.clone(), tid == win.id))
                    })
                    .collect();
                let status_badge =
                    local_terminal_badge(&self.fleet, self.providers.get(&win.surface), &win.title);
                let title_model = TitleBarModel {
                    window_id: win.id.0,
                    title: win.title.clone(),
                    app_id: win.app_id.clone(),
                    focused: win.flags.focused,
                    urgent: win.flags.urgent,
                    tabs,
                    status_badge,
                };
                let anim = self.animator.visual_window(win);
                let title_bar = self.ui_plugins.build_title_bar(
                    &title_model,
                    anim.bounds.width,
                    &self.live_config.theme,
                );
                self.window_titlebars.insert(win.id, title_bar.clone());
                let (screen, selection, texture, src_rect, overlays) =
                    match self.providers.get(&win.surface) {
                        Some(slot) => {
                            let s = slot.as_provider().cell_screen().zip(slot.cell_size()).map(
                                |(scr, cell_size)| {
                                    (
                                        self.screen_with_hovered_link(win.id, win.surface, &scr),
                                        cell_size,
                                    )
                                },
                            );
                            let sel = match slot {
                                HostProvider::Terminal(term) => {
                                    term.selection_bounds().map(|b| CellSelection {
                                        start_row: b.start_row,
                                        start_col: b.start_col,
                                        end_row: b.end_row,
                                        end_col: b.end_col,
                                        block: b.block,
                                        bg: rgba_f32_to_u32(self.live_config.theme.bg_selected.0),
                                        fg: Some(rgba_f32_to_u32(
                                            self.live_config.theme.text_primary.0,
                                        )),
                                    })
                                }
                                _ => None,
                            };
                            let t = slot.as_provider().external_texture();
                            let sr = slot.as_provider().texture_src_rect();
                            let o = slot.overlays();
                            (s, sel, t, sr, o)
                        }
                        None => (None, None, None, None, Vec::new()),
                    };
                let kill_arm_progress = self
                    .kill_arm
                    .progress(&self.window_kill_target(win.id), now);
                prepared.push(PreparedWindow {
                    id: win.id,
                    transform: anim.transform,
                    bounds: anim.bounds,
                    clip: anim.clip,
                    focused: win.flags.focused,
                    urgent: win.flags.urgent,
                    kill_arm_progress,
                    fullscreen: win.flags.fullscreen,
                    opacity: anim.opacity,
                    title_bar,
                    screen,
                    selection,
                    texture,
                    src_rect,
                    overlays,
                    label: win.title.clone(),
                });
            }
        }
        self.flush_plugin_runtime_events();
        prepared
    }

    pub(super) fn build_window_draws(
        prepared: &[PreparedWindow],
        placeholder_color: [f32; 4],
    ) -> Vec<WindowDraw<'_>> {
        prepared
            .iter()
            .map(|pw| {
                let content = if let Some((screen, cell_size)) = &pw.screen {
                    WindowContent::Terminal {
                        screen: screen.as_ref(),
                        cell_size: *cell_size,
                        cursor_visible: screen.cursor.visible && pw.focused,
                        selection: pw.selection,
                    }
                } else if let Some(tex) = pw.texture {
                    WindowContent::Texture {
                        texture_id: tex.texture_id,
                        size_px: (tex.width, tex.height),
                        expect_px: tex.expect_px,
                        premultiplied: tex.premultiplied,
                        src_rect: pw.src_rect,
                    }
                } else {
                    WindowContent::Placeholder {
                        color: placeholder_color,
                        label: &pw.label,
                    }
                };
                WindowDraw {
                    id: pw.id,
                    transform: pw.transform,
                    bounds: pw.bounds,
                    clip: pw.clip,
                    focused: pw.focused,
                    urgent: pw.urgent,
                    kill_arm_progress: pw.kill_arm_progress,
                    opacity: pw.opacity,
                    title_bar: (!pw.fullscreen).then_some(&pw.title_bar),
                    content,
                    overlays: &pw.overlays,
                    glyph_mode: None,
                }
            })
            .collect()
    }

    pub(super) fn render_output(&mut self, output_id: OutputId) {
        if self.screens.get(output_id).is_some_and(|s| {
            let sz = s.window.inner_size();
            sz.width == 0 || sz.height == 0
        }) {
            return;
        }
        let hud_t0 = Instant::now();
        let built_huds = self.build_hud_for_output(output_id);
        // Exclude `perf_hud_layer` (whose bounds cover the whole output) and live `UiTemplate`
        // layers from `hud_hit_regions` so clicks on passive cards pass through to windows
        // underneath; explicit interactive template hit boxes and `close_perf_hud` are handled
        // in `MouseInput`.
        let perf_hud_layer = self.perf_hud_layer;
        let settings_layer = self.settings_layer;
        let guide_layer = self.guide_layer;
        let viewer_layer = self.viewer_layer;
        let hit_regions: Vec<HudHitRegion> = built_huds
            .iter()
            .filter(|(layer_id, _, _)| {
                *layer_id != perf_hud_layer
                    && *layer_id != settings_layer
                    && *layer_id != guide_layer
                    && *layer_id != viewer_layer
                    && !self.templates.values().any(|(lid, _)| lid == layer_id)
            })
            .map(|(layer_id, rect, dl)| HudHitRegion {
                layer_id: *layer_id,
                rect: *rect,
                draw_list: dl.clone(),
            })
            .collect();
        if let Some(out) = self.outputs.get_mut(&output_id) {
            out.hit_regions = hit_regions;
        }

        let prepared = self.prepare_output_windows(output_id);
        let hud_build_ms = hud_t0.elapsed().as_secs_f64() * 1000.0;

        let (Some(gpu), Some(compositor)) = (self.gpu.as_ref(), self.compositor.as_mut()) else {
            return;
        };
        compositor.set_text_render_config(
            gpu,
            glyph_compose::batch::TextRenderConfig {
                gamma: self.live_config.compose.text_gamma,
                softness: self.live_config.compose.text_softness,
                font_weight: self.live_config.compose.font_weight,
            },
        );

        let window_draws = Self::build_window_draws(&prepared, self.live_config.theme.bg_panel.0);
        let hud_draws: Vec<HudLayerDraw<'_>> = built_huds
            .iter()
            .map(|(layer_id, rect, dl)| HudLayerDraw {
                layer_id: *layer_id,
                rect: *rect,
                draw_list: dl,
            })
            .collect();

        let Some(screen) = self.screens.get_mut(output_id) else {
            return;
        };

        let acquire_t0 = Instant::now();
        let frame_tex = match screen.surface.get_current_texture() {
            wgpu::CurrentSurfaceTexture::Success(tex) => tex,
            wgpu::CurrentSurfaceTexture::Suboptimal(tex) => {
                screen.needs_redraw = true;
                tex
            }
            wgpu::CurrentSurfaceTexture::Lost | wgpu::CurrentSurfaceTexture::Outdated => {
                let (w, h) = screen.physical_size();
                screen.reconfigure(gpu, w, h);
                return;
            }
            wgpu::CurrentSurfaceTexture::Timeout
            | wgpu::CurrentSurfaceTexture::Occluded
            | wgpu::CurrentSurfaceTexture::Validation => {
                return;
            }
        };
        let acquire_ms = acquire_t0.elapsed().as_secs_f64() * 1000.0;

        let compose_t0 = Instant::now();
        let color_view = frame_tex
            .texture
            .create_view(&wgpu::TextureViewDescriptor::default());
        let (width, height) = screen.physical_size();
        let target = StageTarget {
            color_view: &color_view,
            depth_view: &screen.depth_view,
            color_format: screen.config.format,
            width,
            height,
            scale_factor: screen.scale_factor,
        };
        let drag_hint = self.drag.drag_hint_for_output(output_id, &self.wm);
        let compose_frame = ComposeFrame {
            output_id,
            camera: screen.camera,
            clear_color: self.live_config.compose.clear_color,
            windows: &window_draws,
            hud_layers: &hud_draws,
            drag_hint,
            glyph_mode: None,
        };

        compositor.render(gpu, target, &compose_frame);
        let compose_ms = compose_t0.elapsed().as_secs_f64() * 1000.0;
        let dump = compositor.inspect_last_plan();

        let present_t0 = Instant::now();
        gpu.queue.present(frame_tex);
        let present_ms = present_t0.elapsed().as_secs_f64() * 1000.0;
        screen.needs_redraw = false;

        let rel_t0 = Instant::now();
        self.flush_completed_gpu_releases();
        let gpu_release_ms = rel_t0.elapsed().as_secs_f64() * 1000.0;

        let frame_now = Instant::now();
        let (prev_frame_at, was_continuous) = match self.outputs.get_mut(&output_id) {
            Some(out) => {
                if dump.is_some() {
                    out.scene_dump = dump;
                }
                let was = (out.last_frame_at, out.continuous_frame);
                out.last_frame_at = Some(frame_now);
                out.continuous_frame = self.prev_control_flow_poll;
                was
            }
            None => (None, false),
        };
        let dt_ms = prev_frame_at.map_or(0.0, |prev| {
            frame_now.saturating_duration_since(prev).as_secs_f64() * 1000.0
        });
        let phases = FramePhases {
            tick_ms: std::mem::take(&mut self.last_tick_phase_ms),
            providers_ms: std::mem::take(&mut self.last_providers_phase_ms),
            hud_build_ms,
            acquire_ms,
            compose_ms,
            present_ms,
            gpu_release_ms,
            dt_ms,
            after_idle: !was_continuous,
        };
        self.metrics
            .record_output_frame_phases(output_id, frame_now, phases);
        let active_transition = self.evaluate_probes();
        if consume_probe_redraw_gate(output_id, active_transition, &mut self.outputs) {
            self.screens.mark_redraw_all();
        }

        // Pace nested Wayland clients at display refresh: complete their frame callbacks
        // and flush immediately so 60/120fps clients never stall a full turn.
        if self.wayland.is_active() {
            let now_ms = self.wayland.now_ms();
            let drawn: Vec<WindowId> = prepared.iter().map(|pw| pw.id).collect();
            for win_id in drawn {
                let Some(sid) = self.wm.windows.get(&win_id).map(|w| w.surface) else {
                    continue;
                };
                if let Some(HostProvider::Wayland(w)) = self.providers.get_mut(&sid) {
                    w.frame_done(now_ms);
                    for cmd in w.take_commands() {
                        self.wayland.send(cmd);
                    }
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::app::tests::ScratchDir;

    #[test]
    fn capture_guards_reject_symlinks_and_permissive_parents() {
        let dir = ScratchDir::new("guards");

        // Atomic PNG write creates valid 0o600 PNG with no leftover temp files.
        let png_path = dir.0.join("shots").join("out.png");
        let rgba = vec![
            255u8, 0, 128, 255, 0, 255, 0, 255, 0, 0, 255, 255, 255, 255, 255, 255,
        ];
        let written = write_png_atomic(&png_path, 2, 2, rgba.clone()).expect("write png");
        assert!(written > 8);
        let raw = std::fs::read(&png_path).expect("read png");
        assert_eq!(&raw[..8], b"\x89PNG\r\n\x1a\n");

        // Reject empty path and existing directory target.
        assert!(verify_capture_target_path(Path::new("")).is_err());
        assert!(verify_capture_target_path(&dir.0.join("shots")).is_err());

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;

            let mode = std::fs::symlink_metadata(&png_path)
                .unwrap()
                .permissions()
                .mode()
                & 0o777;
            assert_eq!(mode, 0o600);

            // Symlink leaf and user-owned symlinked parent dir must be rejected.
            let target = dir.0.join("untouched.png");
            std::fs::write(&target, b"KEEP").unwrap();
            let leaf_link = dir.0.join("link.png");
            std::os::unix::fs::symlink(&target, &leaf_link).unwrap();
            assert!(write_png_atomic(&leaf_link, 2, 2, rgba.clone()).is_err());
            assert_eq!(std::fs::read(&target).unwrap(), b"KEEP");

            let real_dir = dir.0.join("real-cap");
            let nested = real_dir.join("sub");
            std::fs::create_dir_all(&nested).unwrap();
            let dir_link = dir.0.join("link-cap");
            std::os::unix::fs::symlink(&real_dir, &dir_link).unwrap();
            assert!(verify_capture_target_path(&dir_link.join("a.png")).is_err());

            // World-writable symlinked ancestor rejected; private 0o700 euid-owned ancestor allowed.
            std::fs::set_permissions(&real_dir, std::fs::Permissions::from_mode(0o777)).unwrap();
            assert!(verify_capture_target_path(&dir_link.join("sub").join("a.png")).is_err());
            std::fs::set_permissions(&real_dir, std::fs::Permissions::from_mode(0o700)).unwrap();
            write_png_atomic(&dir_link.join("sub").join("a.png"), 2, 2, rgba)
                .expect("private euid-owned symlinked ancestor should succeed");
            assert!(nested.join("a.png").is_file());

            // Root sticky `/tmp` must be accepted for atomic capture output (`stagectl shot /tmp/out.png`).
            let tmp_shot = std::env::temp_dir()
                .join(format!("glyph-stage-shot-check-{}.png", std::process::id()));
            verify_capture_target_path(&tmp_shot)
                .expect("stagectl shot /tmp/<file>.png must succeed");
        }
    }
}
