//! `glyph-compose` + `glyph-gpu` + `winit` rendering adapter and single-pass headless PNG capture.

use std::path::{Path, PathBuf};
use std::sync::Arc;

use anyhow::{anyhow, bail, Context, Result};
use glam::Vec3;
use glyph_compose::fonts::{
    clamp_stage_font_weight, find_bundled_fonts_dir, load_stage_font_with_family_weight_and_emoji,
    load_stage_font_with_weight, DEFAULT_STAGE_FONT_WEIGHT,
};
use glyph_compose::{
    ComposeFrame, HudLayerDraw, StageCamera, StageCompositor, StageFont, StageTarget,
    OFFSCREEN_FORMAT, STAGE_DEPTH_FORMAT,
};
use glyph_gpu::gpu::GpuContext;
use glyph_ui::{
    validate_surface_frame, AppSurface, DesktopThemeBase, FontMetricsSnapshot, GrantedCapabilities,
    SurfaceAction, SurfaceEnv, SurfaceFrame, SurfaceMetrics, ThemePreference, ThemeState,
    ThemeTokens, WakeHandle, DEFAULT_UI_CHAR_ASPECT,
};
use glyph_wm::{LayerSurfaceId, OutputId, Rect2D};
use winit::window::Window;

use crate::prefs::{xdg_data_home, AppPrefs};

/// Maximum bounded swapchain acquire retries before yielding `RenderOutcome::Skipped`.
pub const MAX_ACQUIRE_RETRIES: u8 = 2;

/// Outcome of presenting one live window frame.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RenderOutcome {
    Presented,
    RetryRedraw,
    Occluded,
    Skipped,
}

/// Discover font directories in priority order:
/// 1. Explicit `font_dir` override (if configured and exists)
/// 2. `$XDG_DATA_HOME/glyph3d/fonts` (or `$HOME/.local/share/glyph3d/fonts`)
/// 3. `glyph_compose::fonts::find_bundled_fonts_dir()`
/// 4. System monospace fallback (`None`)
#[must_use]
pub fn discover_font_dirs(font_dir: Option<&Path>) -> Vec<PathBuf> {
    let mut dirs = Vec::new();
    if let Some(configured) = font_dir {
        if configured.is_dir() {
            dirs.push(configured.to_path_buf());
        }
    }
    if let Some(xdg_data) = xdg_data_home() {
        let xdg_fonts = xdg_data.join("glyph3d").join("fonts");
        if xdg_fonts.is_dir() && !dirs.contains(&xdg_fonts) {
            dirs.push(xdg_fonts);
        }
    }
    if let Some(bundled) = find_bundled_fonts_dir() {
        if bundled.is_dir() && !dirs.contains(&bundled) {
            dirs.push(bundled);
        }
    }
    dirs
}

/// Load a [`StageFont`] honoring optional `font_dir`, `family`, and `weight` overrides.
///
/// Preserves the default bundled sparse colour-emoji sheet when available.
#[must_use]
pub fn load_ui_font(
    font_dir: Option<&Path>,
    family: Option<&str>,
    weight: Option<f32>,
) -> Option<StageFont> {
    let family_opt = family.map(str::trim).filter(|s| !s.is_empty());
    let wght = weight
        .map(clamp_stage_font_weight)
        .unwrap_or(DEFAULT_STAGE_FONT_WEIGHT);

    let load_from_dir = |dir: Option<&Path>| -> Option<StageFont> {
        match family_opt {
            None => load_stage_font_with_weight(dir, wght).ok(),
            Some(fam) => {
                // Probe default load first to reuse its SparseEmojiSource when available.
                let emoji = load_stage_font_with_weight(dir, wght)
                    .ok()
                    .and_then(|f| f.emoji_source().cloned());
                load_stage_font_with_family_weight_and_emoji(dir, Some(fam), wght, emoji.clone())
                    .or_else(|_| {
                        load_stage_font_with_family_weight_and_emoji(dir, None, wght, emoji)
                    })
                    .ok()
            }
        }
    };

    for dir in discover_font_dirs(font_dir) {
        if let Some(font) = load_from_dir(Some(&dir)) {
            return Some(font);
        }
    }
    load_from_dir(None)
}

fn ortho_camera(logical_size: (f32, f32)) -> StageCamera {
    StageCamera {
        target: Vec3::new(logical_size.0 * 0.5, -logical_size.1 * 0.5, 0.0),
        ..StageCamera::default()
    }
}

fn build_hud_layers<'a>(
    frame: &'a SurfaceFrame,
    logical_size: (f32, f32),
) -> Vec<HudLayerDraw<'a>> {
    let rect = Rect2D::new(0.0, 0.0, logical_size.0, logical_size.1);
    let mut layers = vec![HudLayerDraw {
        layer_id: LayerSurfaceId(1),
        rect,
        draw_list: &frame.main,
    }];
    if let Some(overlay) = &frame.overlay {
        layers.push(HudLayerDraw {
            layer_id: LayerSurfaceId(2),
            rect,
            draw_list: overlay,
        });
    }
    layers
}

/// Build a [`FontMetricsSnapshot`] reflecting the compositor's loaded font metrics.
#[must_use]
pub fn font_metrics_snapshot(
    compositor: &StageCompositor,
    metrics_gen: u32,
    base_font_px: f32,
) -> FontMetricsSnapshot {
    let aspect = compositor
        .font()
        .map_or(DEFAULT_UI_CHAR_ASPECT, |m| m.aspect);
    FontMetricsSnapshot {
        metrics_gen,
        mono_char_aspect: aspect,
        base_font_px,
        line_height_ratio: 1.35,
        ascent_ratio: 0.80,
        proportional_available: false,
        quantized_weights: Vec::new(),
    }
}

/// Resolve effective `(font_dir, font_family, font_weight)` giving per-app prefs priority over
/// desktop base settings.
#[must_use]
pub fn resolve_effective_font<'a>(
    prefs: &'a AppPrefs,
    desktop_base: &'a DesktopThemeBase,
) -> (Option<PathBuf>, Option<&'a str>, Option<f32>) {
    let dir = prefs.resolved_font_dir();
    let family = prefs
        .resolved_font_family()
        .or(desktop_base.font_family.as_deref());
    let weight = prefs.resolved_font_weight().or(desktop_base.font_weight);
    (dir, family, weight)
}

/// Single-pass headless GPU render of one [`AppSurface`] frame to a PNG at `out_path`.
///
/// Passes real [`FontMetricsSnapshot`] (with loaded `char_aspect`) into `AppSurface::on_attach`
/// and `AppSurface::render`, validates the emitted [`SurfaceFrame`], verifies the rendered PNG is
/// non-blank, writes atomically via temp file + rename, and calls `AppSurface::on_detach`.
///
/// # Errors
/// Returns an error if GPU/font initialization fails, frame validation fails, the image is
/// completely blank, or atomic PNG encoding/rename fails.
pub fn render_capture_to_png(
    surface: &mut dyn AppSurface,
    prefs: &AppPrefs,
    desktop_base: DesktopThemeBase,
    theme_pref: ThemePreference,
    cli_theme: Option<&str>,
    size: (u32, u32),
    out_path: &Path,
) -> Result<()> {
    let w = size.0.clamp(320, 8192);
    let h = size.1.clamp(240, 8192);

    let gpu = std::panic::catch_unwind(|| pollster::block_on(glyph_gpu::gpu::init(None)))
        .map_err(|_| anyhow!("failed to initialize wgpu adapter/device for capture"))?;
    let (font_dir, font_family, font_weight) = resolve_effective_font(prefs, &desktop_base);
    let font = load_ui_font(font_dir.as_deref(), font_family, font_weight);
    let mut compositor = StageCompositor::with_font(&gpu, OFFSCREEN_FORMAT, font);
    if !compositor.has_font() {
        bail!("no font could be loaded for glyph-compose capture");
    }

    let desc = surface.describe();
    let mut theme_state = ThemeState::new(
        desktop_base,
        desc.default_theme,
        theme_pref,
        cli_theme.map(str::to_owned),
    );
    let font_metrics = font_metrics_snapshot(&compositor, 1, theme_state.tokens().font_px);
    let _ = theme_state.set_char_aspect(font_metrics.mono_char_aspect);

    let logical = (w as f32, h as f32);
    let mut env = SurfaceEnv {
        metrics: SurfaceMetrics::new(logical.0, logical.1, 1.0),
        font: font_metrics,
        caps: GrantedCapabilities::local_desktop(&desc.capabilities),
        theme: theme_state.resolved().clone(),
        desktop_theme_name: theme_state.desktop_theme_name().to_owned(),
        theme_pref: theme_state.preference().clone(),
        focused: true,
        visible: true,
    };

    let attach_step = surface.on_attach(&env, WakeHandle::noop());
    for act in attach_step.actions {
        if let SurfaceAction::SetThemePreference { pref } = act {
            if theme_state.set_preference(pref) {
                env.theme = theme_state.resolved().clone();
                env.desktop_theme_name = theme_state.desktop_theme_name().to_owned();
                env.theme_pref = theme_state.preference().clone();
            }
        }
    }

    // Single-pass render (ScrollBox uses live_view_top_px so first frame is exact).
    let frame = surface.render(&env);
    surface.on_detach();

    validate_surface_frame(&frame)
        .map_err(|e| anyhow!("captured SurfaceFrame failed validation: {e}"))?;

    compositor.set_theme(env.theme.tokens.clone());
    let clear_color = frame.clear_color.unwrap_or(env.theme.clear_color);
    let hud_layers = build_hud_layers(&frame, logical);
    let compose = ComposeFrame {
        output_id: OutputId(1),
        camera: ortho_camera(logical),
        clear_color,
        windows: &[],
        hud_layers: &hud_layers,
        drag_hint: None,
        glyph_mode: None,
    };

    let rgba = compositor
        .try_render_to_rgba_scaled(&gpu, w, h, 1.0, &compose)
        .map_err(|e| anyhow!("offscreen render failed: {e}"))?;

    let expected = (w as usize)
        .checked_mul(h as usize)
        .and_then(|px| px.checked_mul(4))
        .ok_or_else(|| anyhow!("RGBA readback size overflow for {w}x{h}"))?;
    if rgba.len() != expected {
        bail!("RGBA readback size mismatch for {w}x{h}");
    }

    // Guard against blank renders.
    let pixels = rgba.as_chunks::<4>().0;
    let first = pixels[0];
    let inked = pixels.iter().filter(|p| **p != first).count();
    if inked == 0 {
        bail!("captured image is completely blank ({w}x{h})");
    }

    if let Some(parent) = out_path.parent().filter(|p| !p.as_os_str().is_empty()) {
        std::fs::create_dir_all(parent)
            .with_context(|| format!("failed to create directory {}", parent.display()))?;
    }
    let tmp = out_path.with_extension(format!("tmp.{}.png", std::process::id()));
    let write_res = (|| -> Result<()> {
        let file = std::fs::File::create(&tmp)?;
        let mut buf = std::io::BufWriter::new(file);
        let mut encoder = png::Encoder::new(&mut buf, w, h);
        encoder.set_color(png::ColorType::Rgba);
        encoder.set_depth(png::BitDepth::Eight);
        encoder.set_compression(png::Compression::Fast);
        encoder.set_filter(png::Filter::Adaptive);
        encoder.write_header()?.write_image_data(&rgba)?;
        std::io::Write::flush(&mut buf)?;
        Ok(())
    })();
    write_res.with_context(|| {
        let _ = std::fs::remove_file(&tmp);
        format!("failed to encode PNG to {}", tmp.display())
    })?;
    std::fs::rename(&tmp, out_path).with_context(|| {
        let _ = std::fs::remove_file(&tmp);
        format!("failed to finalize capture at {}", out_path.display())
    })?;
    Ok(())
}

/// Interactive `winit` window + `wgpu` surface + `StageCompositor` renderer.
pub struct WindowRenderer {
    pub window: Arc<Window>,
    gpu: GpuContext,
    surface: wgpu::Surface<'static>,
    config: wgpu::SurfaceConfiguration,
    depth_view: wgpu::TextureView,
    compositor: StageCompositor,
    pub scale_factor: f32,
    pub logical_size: (f32, f32),
    acquire_retries: u8,
    reconfigure_next: bool,
}

impl WindowRenderer {
    /// Initialize GPU context, `wgpu::Surface`, depth buffer, and `StageCompositor` for `window`.
    ///
    /// Returns `(WindowRenderer, char_aspect)`.
    ///
    /// # Errors
    /// Returns an error if `wgpu` initialization, surface creation, or font loading fails.
    pub fn new(
        window: Arc<Window>,
        font_dir: Option<&Path>,
        font_family: Option<&str>,
        font_weight: Option<f32>,
        initial_theme: ThemeTokens,
    ) -> Result<(Self, Option<f32>)> {
        let gpu = std::panic::catch_unwind(|| pollster::block_on(glyph_gpu::gpu::init(None)))
            .map_err(|_| anyhow!("failed to initialize wgpu adapter/device"))?;

        let surface = gpu
            .instance
            .create_surface(Arc::clone(&window))
            .context("failed to create wgpu surface for window")?;

        let caps = surface.get_capabilities(&gpu.adapter);
        if caps.formats.is_empty() {
            bail!("GPU adapter reports no compatible surface formats");
        }
        let format = caps
            .formats
            .iter()
            .copied()
            .find(wgpu::TextureFormat::is_srgb)
            .unwrap_or(caps.formats[0]);

        let phys = window.inner_size();
        let width = phys.width.max(1);
        let height = phys.height.max(1);
        let scale_factor = (window.scale_factor() as f32).max(0.25);

        let config = wgpu::SurfaceConfiguration {
            usage: wgpu::TextureUsages::RENDER_ATTACHMENT,
            format,
            color_space: wgpu::SurfaceColorSpace::Auto,
            width,
            height,
            present_mode: wgpu::PresentMode::Fifo,
            desired_maximum_frame_latency: 2,
            alpha_mode: caps.alpha_modes[0],
            view_formats: vec![],
        };
        surface.configure(&gpu.device, &config);
        let depth_view = glyph_gpu::create_depth(&gpu.device, STAGE_DEPTH_FORMAT, width, height);

        let font = load_ui_font(font_dir, font_family, font_weight);
        let mut compositor = StageCompositor::with_font(&gpu, format, font);
        if !compositor.has_font() {
            bail!("no font could be loaded for glyph-compose window");
        }
        let font_aspect = compositor.font().map(|m| m.aspect);
        compositor.set_theme(initial_theme);

        let logical_size = (width as f32 / scale_factor, height as f32 / scale_factor);

        Ok((
            Self {
                window,
                gpu,
                surface,
                config,
                depth_view,
                compositor,
                scale_factor,
                logical_size,
                acquire_retries: 0,
                reconfigure_next: false,
            },
            font_aspect,
        ))
    }

    /// Current loaded font `char_aspect` (`advance / font_px`), if any.
    #[must_use]
    pub fn font_aspect(&self) -> Option<f32> {
        self.compositor.font().map(|m| m.aspect)
    }

    /// Build a [`FontMetricsSnapshot`] from the currently loaded compositor font.
    #[must_use]
    pub fn font_metrics(&self, metrics_gen: u32, base_font_px: f32) -> FontMetricsSnapshot {
        font_metrics_snapshot(&self.compositor, metrics_gen, base_font_px)
    }

    /// Live-reload the compositor font with updated `family`, `weight`, and/or `font_dir`,
    /// returning the updated `char_aspect` on success (leaving the existing font intact on error).
    pub fn reload_font(
        &mut self,
        family: Option<&str>,
        weight: Option<f32>,
        font_dir: Option<&Path>,
    ) -> Option<f32> {
        let Some(fresh) = load_ui_font(font_dir, family, weight) else {
            log::warn!(
                "glyph-app: live font reload failed (family={family:?}, weight={weight:?}); \
                 keeping active font"
            );
            return None;
        };
        let next_comp = StageCompositor::with_font(&self.gpu, self.config.format, Some(fresh));
        if !next_comp.has_font() {
            return None;
        }
        self.compositor = next_comp;
        self.compositor.font().map(|m| m.aspect)
    }

    fn clamped_dims(&self, width: u32, height: u32) -> (u32, u32) {
        let max_dim = self.gpu.device.limits().max_texture_dimension_2d.max(1);
        (width.clamp(1, max_dim), height.clamp(1, max_dim))
    }

    fn reconfigure_surface(&mut self, width: u32, height: u32) {
        if width == 0 || height == 0 {
            return;
        }
        let (w, h) = self.clamped_dims(width, height);
        self.config.width = w;
        self.config.height = h;
        self.surface.configure(&self.gpu.device, &self.config);
        self.depth_view = glyph_gpu::create_depth(&self.gpu.device, STAGE_DEPTH_FORMAT, w, h);
        self.logical_size = (w as f32 / self.scale_factor, h as f32 / self.scale_factor);
        self.reconfigure_next = false;
    }

    /// Resize the swapchain and optionally update the display scale factor.
    pub fn resize(&mut self, width: u32, height: u32, scale_factor: Option<f64>) {
        if let Some(sf) = scale_factor {
            self.scale_factor = (sf as f32).max(0.25);
        }
        self.acquire_retries = 0;
        self.reconfigure_surface(width, height);
    }

    /// Synchronize swapchain & `logical_size` against `window.inner_size()` BEFORE building UI.
    /// Returns `Some((logical_size, resized))` or `None` when minimized/zero-sized.
    pub fn sync_surface_size(&mut self) -> Option<((f32, f32), bool)> {
        let phys = self.window.inner_size();
        if phys.width == 0 || phys.height == 0 {
            return None;
        }
        let (w, h) = self.clamped_dims(phys.width, phys.height);
        let changed = w != self.config.width || h != self.config.height;
        if changed {
            self.reconfigure_surface(w, h);
        }
        Some((self.logical_size, changed))
    }

    /// Render a [`SurfaceFrame`] (`main` + optional `overlay` + `clear_color`) to the live
    /// swapchain with bounded acquire recovery (`MAX_ACQUIRE_RETRIES = 2`).
    pub fn render(
        &mut self,
        theme: &ThemeTokens,
        fallback_clear_color: [f32; 4],
        frame: &SurfaceFrame,
    ) -> RenderOutcome {
        let phys = self.window.inner_size();
        if phys.width == 0 || phys.height == 0 {
            return RenderOutcome::Skipped;
        }
        let (w, h) = self.clamped_dims(phys.width, phys.height);
        if self.reconfigure_next || w != self.config.width || h != self.config.height {
            self.reconfigure_surface(w, h);
        }

        self.compositor.set_theme(theme.clone());

        let (surface_tex, suboptimal) = match self.surface.get_current_texture() {
            wgpu::CurrentSurfaceTexture::Success(tex) => {
                self.acquire_retries = 0;
                (tex, false)
            }
            wgpu::CurrentSurfaceTexture::Suboptimal(tex) => {
                self.acquire_retries = 0;
                (tex, true)
            }
            wgpu::CurrentSurfaceTexture::Lost | wgpu::CurrentSurfaceTexture::Outdated => {
                let outcome = step_acquire_retry(&mut self.acquire_retries);
                self.reconfigure_surface(w, h);
                return outcome;
            }
            wgpu::CurrentSurfaceTexture::Occluded => {
                self.acquire_retries = 0;
                return RenderOutcome::Occluded;
            }
            wgpu::CurrentSurfaceTexture::Timeout | wgpu::CurrentSurfaceTexture::Validation => {
                self.acquire_retries = 0;
                return RenderOutcome::Skipped;
            }
        };

        let color_view = surface_tex
            .texture
            .create_view(&wgpu::TextureViewDescriptor::default());
        let target = StageTarget {
            color_view: &color_view,
            depth_view: &self.depth_view,
            color_format: self.config.format,
            width: self.config.width,
            height: self.config.height,
            scale_factor: self.scale_factor,
        };
        let clear_color = frame.clear_color.unwrap_or(fallback_clear_color);
        let hud_layers = build_hud_layers(frame, self.logical_size);
        let compose = ComposeFrame {
            output_id: OutputId(1),
            camera: ortho_camera(self.logical_size),
            clear_color,
            windows: &[],
            hud_layers: &hud_layers,
            drag_hint: None,
            glyph_mode: None,
        };

        self.compositor.render(&self.gpu, target, &compose);
        self.window.pre_present_notify();
        self.gpu.queue.present(surface_tex);
        if suboptimal {
            self.reconfigure_next = true;
        }
        RenderOutcome::Presented
    }
}

fn step_acquire_retry(retries: &mut u8) -> RenderOutcome {
    if *retries < MAX_ACQUIRE_RETRIES {
        *retries += 1;
        RenderOutcome::RetryRedraw
    } else {
        // Reset retry counter after yielding to backoff so recovery never latches permanently
        // across VT switches or GPU resets.
        *retries = 0;
        RenderOutcome::Skipped
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn acquire_retry_bound_stops_after_max_retries_and_resets_for_recovery() {
        let mut retries = 0u8;
        assert_eq!(step_acquire_retry(&mut retries), RenderOutcome::RetryRedraw);
        assert_eq!(step_acquire_retry(&mut retries), RenderOutcome::RetryRedraw);
        assert_eq!(step_acquire_retry(&mut retries), RenderOutcome::Skipped);
        assert_eq!(
            retries, 0,
            "counter resets so next backoff cycle can recover"
        );
        assert_eq!(step_acquire_retry(&mut retries), RenderOutcome::RetryRedraw);
    }

    #[test]
    fn bundled_font_discovers_and_loads_with_valid_aspect() {
        let font = load_ui_font(None, None, None).expect("bundled or system font loads");
        assert!(
            font.aspect > 0.25 && font.aspect < 1.2,
            "unexpected font aspect {}",
            font.aspect
        );
    }
}
