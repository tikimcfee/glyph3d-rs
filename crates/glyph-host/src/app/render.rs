//! Drawing a frame: provider pixel uploads, per-output window preparation, render and
//! capture.

use super::*;

pub(super) static CAPTURE_TMP_SEQ: AtomicU64 = AtomicU64::new(0);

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
    let base_name = path
        .file_name()
        .and_then(|n| n.to_str())
        .ok_or_else(|| format!("invalid capture filename {}", path.display()))?;
    let seq = CAPTURE_TMP_SEQ.fetch_add(1, Ordering::Relaxed);
    let tmp_path = path.with_file_name(format!("{base_name}.tmp.{}.{seq}", std::process::id()));
    let write_res: io::Result<()> = (|| {
        let mut opts = std::fs::OpenOptions::new();
        opts.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            opts.mode(0o600).custom_flags(libc::O_NOFOLLOW);
        }
        let mut f = opts.open(&tmp_path)?;
        f.write_all(&bytes)?;
        f.sync_all()?;
        Ok(())
    })();
    if let Err(err) = write_res {
        let _ = std::fs::remove_file(&tmp_path);
        return Err(format!(
            "failed writing temp capture {}: {err}",
            tmp_path.display()
        ));
    }
    if let Err(err) = verify_capture_target_path(path) {
        let _ = std::fs::remove_file(&tmp_path);
        return Err(err);
    }
    if let Err(err) = std::fs::rename(&tmp_path, path) {
        let _ = std::fs::remove_file(&tmp_path);
        return Err(format!(
            "failed committing capture {} -> {}: {err}",
            tmp_path.display(),
            path.display()
        ));
    }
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

        let window_draws = Self::build_window_draws(&prepared, self.theme.bg_panel.0);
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
                let title_bar =
                    self.ui_plugins
                        .build_title_bar(&title_model, anim.bounds.width, &self.theme);
                self.window_titlebars.insert(win.id, title_bar.clone());
                let (screen, texture, src_rect, overlays) = match self.providers.get(&win.surface) {
                    Some(slot) => {
                        let s = slot.as_provider().cell_screen().zip(slot.cell_size());
                        let t = slot.as_provider().external_texture();
                        let sr = slot.as_provider().texture_src_rect();
                        let o = slot.overlays();
                        (s, t, sr, o)
                    }
                    None => (None, None, None, Vec::new()),
                };
                let kill_arm_progress = self.kill_arm.window_progress(win.id, now);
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
        let hit_regions: Vec<HudHitRegion> = built_huds
            .iter()
            .filter(|(layer_id, _, _)| {
                *layer_id != perf_hud_layer
                    && *layer_id != settings_layer
                    && !self.templates.values().any(|(lid, _)| lid == layer_id)
            })
            .map(|(layer_id, rect, dl)| HudHitRegion {
                layer_id: *layer_id,
                rect: *rect,
                draw_list: dl.clone(),
            })
            .collect();
        self.hud_hit_regions.insert(output_id, hit_regions);

        let prepared = self.prepare_output_windows(output_id);
        let hud_build_ms = hud_t0.elapsed().as_secs_f64() * 1000.0;

        let (Some(gpu), Some(compositor)) = (self.gpu.as_ref(), self.compositor.as_mut()) else {
            return;
        };

        let window_draws = Self::build_window_draws(&prepared, self.theme.bg_panel.0);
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
        if let Some(dump) = compositor.inspect_last_plan() {
            self.last_scene_dumps.insert(output_id, dump);
        }

        let present_t0 = Instant::now();
        gpu.queue.present(frame_tex);
        let present_ms = present_t0.elapsed().as_secs_f64() * 1000.0;
        screen.needs_redraw = false;

        let rel_t0 = Instant::now();
        self.flush_completed_gpu_releases();
        let gpu_release_ms = rel_t0.elapsed().as_secs_f64() * 1000.0;

        let frame_now = Instant::now();
        let dt_ms = self
            .last_output_frame_at
            .insert(output_id, frame_now)
            .map_or(0.0, |prev| {
                frame_now.saturating_duration_since(prev).as_secs_f64() * 1000.0
            });
        let was_continuous = self
            .output_continuous_frame
            .get(&output_id)
            .copied()
            .unwrap_or(false);
        self.output_continuous_frame
            .insert(output_id, self.prev_control_flow_poll);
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
        let all_outputs = self.screens.output_ids();
        if consume_probe_redraw_gate(
            output_id,
            active_transition,
            all_outputs,
            &mut self.probe_redraw_pending,
        ) {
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
    use crate::app::config::read_bounded_shader_file;
    use crate::app::tests::ScratchDir;

    #[test]
    fn read_bounded_shader_file_and_capture_guards_reject_symlinks_fifos_and_oversize() {
        let dir = ScratchDir::new("guards");

        // 1. Valid shader read + oversize & non-UTF-8 rejection.
        let good = dir.0.join("ok.wgsl");
        std::fs::write(&good, "@vertex fn vs() {}\n").unwrap();
        assert_eq!(
            read_bounded_shader_file(&good).expect("read good wgsl"),
            "@vertex fn vs() {}\n"
        );
        let bad_utf8 = dir.0.join("bad.wgsl");
        std::fs::write(&bad_utf8, [0xffu8, 0xfe, 0xfd]).unwrap();
        assert!(read_bounded_shader_file(&bad_utf8).is_err());

        let huge = dir.0.join("huge.wgsl");
        std::fs::write(
            &huge,
            vec![b'a'; (crate::live_config::MAX_WATCHED_FILE_BYTES + 8) as usize],
        )
        .unwrap();
        assert!(read_bounded_shader_file(&huge).is_err());

        // 2. Atomic PNG write creates valid 0o600 PNG with no leftover temp files.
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

            // FIFO must be rejected immediately without blocking.
            let fifo = dir.0.join("shader.fifo");
            let c_fifo = std::ffi::CString::new(fifo.to_str().unwrap()).unwrap();
            // SAFETY: valid nul-terminated C path pointer for `mkfifo`.
            assert_eq!(unsafe { libc::mkfifo(c_fifo.as_ptr(), 0o600) }, 0);
            assert!(read_bounded_shader_file(&fifo).is_err());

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
