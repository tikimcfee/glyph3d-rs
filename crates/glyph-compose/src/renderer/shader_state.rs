//! Stage pipeline registry, persistent pipeline cache lifecycle, and atomic WGSL shader
//! hot-reload (including unified `glyph_field_derived.wgsl` override lowering).

use std::collections::HashMap;
use std::path::PathBuf;
use std::time::Instant;

use glyph_field::Footprint;
use glyph_gpu::{FieldTargets, PipeMode as FieldPipeMode};
use glyph_port::StageShaderKind;

use crate::batch::DRAW_UNIFORM_SIZE;
use crate::shaders::{
    GLYPH_FIELD_DERIVED_WGSL, STAGE_CELLS_CACHED_WGSL, STAGE_QUAD_NV12_WGSL, STAGE_QUAD_WGSL,
    STAGE_SHAPES_WGSL,
};

use super::pipelines::{PipeKey, PipeKind, PipelineFactory, Pipelines, NORMAL_SET};
use super::reload;
use super::{lock_or_recover, ShaderReloadReport, StageCompositor, STAGE_DEPTH_FORMAT};

/// Hot-reloaded override modules & pipelines for `StageShaderKind::Cells` (unified
/// `glyph_field_derived.wgsl`). `None` during normal execution so Stage shares `shared_pipelines`.
/// Keeps the canonical un-lowered WGSL source so toggling `gles_downlevel` lazily re-lowers and
/// builds matching pipelines instead of reusing a mismatched shader module.
pub(super) struct CellsOverride {
    src: String,
    desktop_module: Option<wgpu::ShaderModule>,
    gles_module: Option<wgpu::ShaderModule>,
    pub(super) pipelines: HashMap<FieldTargets, wgpu::RenderPipeline>,
}

/// Bind group layouts, pipeline layouts, live WGSL modules, per-format pipeline tables,
/// optional `Cells` hot-reload override, and persistent pipeline cache owned by [`StageCompositor`].
pub(super) struct StagePipelines {
    pub(super) draw_bgl: wgpu::BindGroupLayout,
    pub(super) quad_bgl: wgpu::BindGroupLayout,
    pub(super) quad_nv12_bgl: wgpu::BindGroupLayout,
    shapes_layout: wgpu::PipelineLayout,
    quad_layout: wgpu::PipelineLayout,
    quad_nv12_layout: wgpu::PipelineLayout,
    shapes_module: wgpu::ShaderModule,
    cells_cached_module: wgpu::ShaderModule,
    quad_module: wgpu::ShaderModule,
    quad_nv12_module: wgpu::ShaderModule,
    pub(super) by_format: HashMap<wgpu::TextureFormat, Pipelines>,
    /// Hot-reloaded override for `StageShaderKind::Cells` (`None` uses `shared_pipelines`).
    pub(super) cells_override: Option<CellsOverride>,
    /// Persistent Vulkan pipeline cache (`None` without `PIPELINE_CACHE`, e.g. on Metal).
    pipeline_cache: Option<wgpu::PipelineCache>,
    pipeline_cache_path: Option<PathBuf>,
}

impl StagePipelines {
    pub(super) fn new(device: &wgpu::Device, adapter: &wgpu::Adapter) -> Self {
        let vf = wgpu::ShaderStages::VERTEX | wgpu::ShaderStages::FRAGMENT;
        let draw_bgl = device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
            label: Some("glyph-compose draw bgl"),
            entries: &[wgpu::BindGroupLayoutEntry {
                binding: 0,
                visibility: vf,
                ty: wgpu::BindingType::Buffer {
                    ty: wgpu::BufferBindingType::Uniform,
                    has_dynamic_offset: true,
                    min_binding_size: wgpu::BufferSize::new(DRAW_UNIFORM_SIZE),
                },
                count: None,
            }],
        });
        let quad_bgl = device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
            label: Some("glyph-compose quad bgl"),
            entries: &[
                wgpu::BindGroupLayoutEntry {
                    binding: 0,
                    visibility: wgpu::ShaderStages::FRAGMENT,
                    ty: wgpu::BindingType::Texture {
                        sample_type: wgpu::TextureSampleType::Float { filterable: true },
                        view_dimension: wgpu::TextureViewDimension::D2,
                        multisampled: false,
                    },
                    count: None,
                },
                wgpu::BindGroupLayoutEntry {
                    binding: 1,
                    visibility: wgpu::ShaderStages::FRAGMENT,
                    ty: wgpu::BindingType::Sampler(wgpu::SamplerBindingType::Filtering),
                    count: None,
                },
            ],
        });
        let quad_nv12_bgl = device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
            label: Some("glyph-compose quad nv12 bgl"),
            entries: &[
                wgpu::BindGroupLayoutEntry {
                    binding: 0,
                    visibility: wgpu::ShaderStages::FRAGMENT,
                    ty: wgpu::BindingType::Texture {
                        sample_type: wgpu::TextureSampleType::Float { filterable: true },
                        view_dimension: wgpu::TextureViewDimension::D2,
                        multisampled: false,
                    },
                    count: None,
                },
                wgpu::BindGroupLayoutEntry {
                    binding: 1,
                    visibility: wgpu::ShaderStages::FRAGMENT,
                    ty: wgpu::BindingType::Texture {
                        sample_type: wgpu::TextureSampleType::Float { filterable: true },
                        view_dimension: wgpu::TextureViewDimension::D2,
                        multisampled: false,
                    },
                    count: None,
                },
                wgpu::BindGroupLayoutEntry {
                    binding: 2,
                    visibility: wgpu::ShaderStages::FRAGMENT,
                    ty: wgpu::BindingType::Sampler(wgpu::SamplerBindingType::Filtering),
                    count: None,
                },
            ],
        });
        let layout = |label: &str, bgls: &[Option<&wgpu::BindGroupLayout>]| {
            device.create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
                label: Some(label),
                bind_group_layouts: bgls,
                immediate_size: 0,
            })
        };
        let shapes_layout = layout("glyph-compose shapes pl", &[Some(&draw_bgl)]);
        let quad_layout = layout("glyph-compose quad pl", &[Some(&draw_bgl), Some(&quad_bgl)]);
        let quad_nv12_layout = layout(
            "glyph-compose quad nv12 pl",
            &[Some(&draw_bgl), Some(&quad_nv12_bgl)],
        );
        let module = |label: &str, src: &str| {
            device.create_shader_module(wgpu::ShaderModuleDescriptor {
                label: Some(label),
                source: wgpu::ShaderSource::Wgsl(src.into()),
            })
        };
        let shapes_module = module("stage_shapes.wgsl", STAGE_SHAPES_WGSL);
        let cells_cached_module = module("stage_cells_cached.wgsl", STAGE_CELLS_CACHED_WGSL);
        let quad_module = module("stage_quad.wgsl", STAGE_QUAD_WGSL);
        let quad_nv12_module = module("stage_quad_nv12.wgsl", STAGE_QUAD_NV12_WGSL);
        let (pipeline_cache, pipeline_cache_path) =
            match super::pipelines::open_pipeline_cache(device, adapter) {
                Some((cache, path)) => (Some(cache), Some(path)),
                None => (None, None),
            };
        Self {
            draw_bgl,
            quad_bgl,
            quad_nv12_bgl,
            shapes_layout,
            quad_layout,
            quad_nv12_layout,
            shapes_module,
            cells_cached_module,
            quad_module,
            quad_nv12_module,
            by_format: HashMap::new(),
            cells_override: None,
            pipeline_cache,
            pipeline_cache_path,
        }
    }

    fn factory<'a>(&'a self, device: &'a wgpu::Device) -> PipelineFactory<'a> {
        PipelineFactory {
            device,
            cache: self.pipeline_cache.as_ref(),
            shapes_layout: &self.shapes_layout,
            quad_layout: &self.quad_layout,
            quad_nv12_layout: &self.quad_nv12_layout,
        }
    }

    fn module(&self, kind: PipeKind) -> &wgpu::ShaderModule {
        match kind {
            PipeKind::Shapes => &self.shapes_module,
            PipeKind::Quad => &self.quad_module,
            PipeKind::QuadNv12 => &self.quad_nv12_module,
            PipeKind::CellsCached => &self.cells_cached_module,
        }
    }

    pub(super) fn get_format(&self, format: wgpu::TextureFormat) -> &Pipelines {
        &self.by_format[&format]
    }

    pub(super) fn override_field_pipeline(
        &self,
        targets: FieldTargets,
    ) -> Option<&wgpu::RenderPipeline> {
        self.cells_override
            .as_ref()
            .and_then(|o| o.pipelines.get(&targets))
    }

    pub(super) fn cache(&self) -> Option<&wgpu::PipelineCache> {
        self.pipeline_cache.as_ref()
    }

    pub(super) fn save_cache(&self) {
        if let (Some(cache), Some(path)) = (&self.pipeline_cache, &self.pipeline_cache_path) {
            if let Err(e) = super::pipelines::save_pipeline_cache(cache, path) {
                log::warn!("glyph-compose: pipeline cache not saved: {e}");
            }
        }
    }
}

fn lower_cells_src(
    src: &str,
    gles_downlevel: bool,
    footprint: Footprint,
) -> Result<String, String> {
    if gles_downlevel {
        std::panic::catch_unwind(|| glyph_field_derived::gles_source(src)).map_err(|_| {
            "glyph_field_derived.wgsl: shader cannot be lowered to GLES 3.1 (required anchors missing)"
                .to_owned()
        })
    } else if footprint == Footprint::Analytic {
        Ok(
            std::panic::catch_unwind(|| glyph_field::analytic_source(src))
                .unwrap_or_else(|_| src.to_owned()),
        )
    } else {
        Ok(src.to_owned())
    }
}

/// Run `f` inside `Validation`, `Internal`, and `OutOfMemory` wgpu error scopes, returning
/// `Ok(output)` when all three scopes are clean or `Err(first_error)` (preferring validation
/// errors over internal/OOM errors) while dropping partial GPU objects built inside `f`.
fn with_validation_error_scope<T>(
    device: &wgpu::Device,
    f: impl FnOnce() -> T,
) -> Result<T, wgpu::Error> {
    let scope_val = device.push_error_scope(wgpu::ErrorFilter::Validation);
    let scope_int = device.push_error_scope(wgpu::ErrorFilter::Internal);
    let scope_oom = device.push_error_scope(wgpu::ErrorFilter::OutOfMemory);
    let output = f();
    let err_oom = pollster::block_on(scope_oom.pop());
    let err_int = pollster::block_on(scope_int.pop());
    let err_val = pollster::block_on(scope_val.pop());
    if let Some(err) = err_val.or(err_int).or(err_oom) {
        return Err(err);
    }
    Ok(output)
}

fn format_reload_gpu_error(file_name: &str, err: &wgpu::Error) -> String {
    match err {
        wgpu::Error::Validation { .. } => {
            format!("{file_name}: GPU pipeline validation failed: {err}")
        }
        wgpu::Error::Internal { .. } | wgpu::Error::OutOfMemory { .. } => {
            format!("{file_name}: GPU pipeline build failed: {err}")
        }
    }
}

impl StageCompositor {
    /// Atomically validate and reload one WGSL shader across every active pipeline format.
    ///
    /// 1. `naga` parses and validates `src`, then checks the stage ABI (`Shapes` / `Quad`
    ///    `DrawUniform` layout, or `Cells` 3-bind-group `glyph_field_derived.wgsl` layout)
    ///    without touching the device.
    /// 2. Inside one validation/internal/OOM error scope, the module and every active pipeline
    ///    variant of that kind are rebuilt for every colour format rendered so far.
    /// 3. Zero errors: the new module and pipelines replace the old ones together. Any error:
    ///    every new object is dropped and live pipelines stay untouched.
    ///
    /// # Errors
    /// The `naga` or `wgpu` validation message; the compositor keeps drawing the previous shader.
    pub fn reload_shader(
        &mut self,
        device: &wgpu::Device,
        kind: StageShaderKind,
        src: &str,
    ) -> Result<ShaderReloadReport, String> {
        reload::check_stage_wgsl(kind, src)?;
        let started = Instant::now();
        if kind == StageShaderKind::Cells {
            return self.reload_cells_shader(device, src, started);
        }
        let target_kind = PipeKind::from_stage(kind).expect("handled Cells above");

        let (module, rebuilt) = with_validation_error_scope(device, || {
            let module = device.create_shader_module(wgpu::ShaderModuleDescriptor {
                label: Some(kind.file_name()),
                source: wgpu::ShaderSource::Wgsl(src.into()),
            });
            let factory = self.stage_pipelines.factory(device);
            let mut rebuilt: Vec<(wgpu::TextureFormat, PipeKey, wgpu::RenderPipeline)> = Vec::new();
            for (format, pipes) in &self.stage_pipelines.by_format {
                for key in pipes.0.keys().filter(|k| k.kind == target_kind) {
                    rebuilt.push((*format, *key, factory.build(*key, &module, *format)));
                }
            }
            (module, rebuilt)
        })
        .map_err(|err| format_reload_gpu_error(kind.file_name(), &err))?;
        let compile_ms = started.elapsed().as_secs_f64() * 1000.0;
        let mut formats: Vec<wgpu::TextureFormat> = Vec::new();
        for (format, key, pipeline) in rebuilt {
            if !formats.contains(&format) {
                formats.push(format);
            }
            if let Some(pipes) = self.stage_pipelines.by_format.get_mut(&format) {
                pipes.0.insert(key, pipeline);
            }
        }
        match kind {
            StageShaderKind::Shapes => self.stage_pipelines.shapes_module = module,
            StageShaderKind::Quad => self.stage_pipelines.quad_module = module,
            StageShaderKind::Cells => unreachable!("handled above"),
        }
        log::info!(
            "glyph-compose: reloaded {} in {compile_ms:.1} ms across {} format(s)",
            kind.file_name(),
            formats.len()
        );
        Ok(ShaderReloadReport {
            shader: kind,
            compile_ms,
            formats_rebuilt: formats.len(),
        })
    }

    fn reload_cells_shader(
        &mut self,
        device: &wgpu::Device,
        src: &str,
        started: Instant,
    ) -> Result<ShaderReloadReport, String> {
        let effective_src = lower_cells_src(src, self.gles_downlevel, self.footprint)?;

        let formats: Vec<wgpu::TextureFormat> =
            self.stage_pipelines.by_format.keys().copied().collect();
        let mut target_keys: Vec<FieldTargets> = Vec::new();
        for &format in &formats {
            target_keys.push(self.scene_field_targets(format, FieldPipeMode::Normal));
            let overdraw_key = self.scene_field_targets(format, FieldPipeMode::Overdraw);
            let need_overdraw = self.debug_overlay.overdraw
                || self
                    .stage_pipelines
                    .cells_override
                    .as_ref()
                    .is_some_and(|o| o.pipelines.contains_key(&overdraw_key))
                || self.lock_pipelines().get_cached(overdraw_key).is_some();
            if need_overdraw {
                target_keys.push(overdraw_key);
            }
        }
        if let Some(cache) = self.glyph_cache.as_ref() {
            target_keys.push(self.bake_field_targets(cache.format));
        }

        let (module, built) = with_validation_error_scope(device, || {
            let module = device.create_shader_module(wgpu::ShaderModuleDescriptor {
                label: Some(StageShaderKind::Cells.file_name()),
                source: wgpu::ShaderSource::Wgsl(effective_src.into()),
            });
            let shared = self.lock_pipelines();
            let built: HashMap<FieldTargets, wgpu::RenderPipeline> = target_keys
                .into_iter()
                .map(|t| {
                    let label = format!("glyph-compose derived override {:?}", t.pipe_mode);
                    let pipe = shared.build_pipeline_with_module(
                        device,
                        &module,
                        t,
                        &label,
                        self.stage_pipelines.cache(),
                    );
                    (t, pipe)
                })
                .collect();
            (module, built)
        })
        .map_err(|err| format_reload_gpu_error(StageShaderKind::Cells.file_name(), &err))?;
        let compile_ms = started.elapsed().as_secs_f64() * 1000.0;
        let (desktop_module, gles_module) = if self.gles_downlevel {
            (None, Some(module))
        } else {
            (Some(module), None)
        };
        self.stage_pipelines.cells_override = Some(CellsOverride {
            src: src.to_owned(),
            desktop_module,
            gles_module,
            pipelines: built,
        });
        if let Some(cache) = self.glyph_cache.as_mut() {
            // Re-bake cached tiles against the newly reloaded glyph coverage shader.
            cache.atlas.clear();
        }
        log::info!(
            "glyph-compose: reloaded {} in {compile_ms:.1} ms across {} format(s)",
            StageShaderKind::Cells.file_name(),
            formats.len()
        );
        Ok(ShaderReloadReport {
            shader: StageShaderKind::Cells,
            compile_ms,
            formats_rebuilt: formats.len(),
        })
    }

    /// Restore one WGSL shader back to its compiled-in embedded source.
    ///
    /// # Errors
    /// As [`Self::reload_shader`] (the built-in source only fails on a device error).
    pub fn reset_shader(
        &mut self,
        device: &wgpu::Device,
        kind: StageShaderKind,
    ) -> Result<ShaderReloadReport, String> {
        match kind {
            StageShaderKind::Shapes => self.reload_shader(device, kind, STAGE_SHAPES_WGSL),
            StageShaderKind::Quad => self.reload_shader(device, kind, STAGE_QUAD_WGSL),
            StageShaderKind::Cells => {
                let report = self.reload_shader(device, kind, GLYPH_FIELD_DERIVED_WGSL)?;
                // Return to sharing the central `DerivedPipelines` cache after validating reset.
                self.stage_pipelines.cells_override = None;
                let formats: Vec<wgpu::TextureFormat> =
                    self.stage_pipelines.by_format.keys().copied().collect();
                for format in formats {
                    let normal = self.scene_field_targets(format, FieldPipeMode::Normal);
                    self.ensure_field_pipeline(device, normal);
                }
                Ok(report)
            }
        }
    }

    /// Persist the pipeline cache to disk (no-op without `PIPELINE_CACHE`, e.g. on Metal).
    /// Atomic and safe to call any number of times; call it on shutdown or after a reload.
    /// A failed write is logged, never fatal.
    pub fn save_pipeline_cache(&self) {
        self.stage_pipelines.save_cache();
    }

    pub(super) fn scene_field_targets(
        &self,
        format: wgpu::TextureFormat,
        mode: FieldPipeMode,
    ) -> FieldTargets {
        FieldTargets::scene(format, STAGE_DEPTH_FORMAT, 1, self.footprint)
            .with_mode(mode)
            .with_gles(self.gles_downlevel)
    }

    pub(super) fn bake_field_targets(&self, format: wgpu::TextureFormat) -> FieldTargets {
        FieldTargets::flat(format, 1, self.footprint, FieldPipeMode::Mask)
            .with_gles(self.gles_downlevel)
    }

    pub(super) fn ensure_field_pipeline(&mut self, device: &wgpu::Device, targets: FieldTargets) {
        if self.stage_pipelines.cells_override.is_some() {
            let needs_build = self
                .stage_pipelines
                .cells_override
                .as_ref()
                .is_some_and(|ov| !ov.pipelines.contains_key(&targets));
            if !needs_build {
                return;
            }
            let have_module = self
                .stage_pipelines
                .cells_override
                .as_ref()
                .is_some_and(|ov| {
                    if targets.gles_downlevel {
                        ov.gles_module.is_some()
                    } else {
                        ov.desktop_module.is_some()
                    }
                });
            if !have_module {
                let src = self
                    .stage_pipelines
                    .cells_override
                    .as_ref()
                    .expect("checked above")
                    .src
                    .clone();
                match lower_cells_src(&src, targets.gles_downlevel, self.footprint) {
                    Ok(effective_src) => {
                        let label =
                            format!("glyph-compose derived override {:?}", targets.pipe_mode);
                        match with_validation_error_scope(device, || {
                            let module =
                                device.create_shader_module(wgpu::ShaderModuleDescriptor {
                                    label: Some(StageShaderKind::Cells.file_name()),
                                    source: wgpu::ShaderSource::Wgsl(effective_src.into()),
                                });
                            let shared = lock_or_recover(&self.shared_pipelines);
                            let pipe = shared.build_pipeline_with_module(
                                device,
                                &module,
                                targets,
                                &label,
                                self.stage_pipelines.cache(),
                            );
                            (module, pipe)
                        }) {
                            Err(err) => {
                                log::warn!(
                                    "glyph-compose: hot-reloaded glyph_field_derived.wgsl failed for gles_downlevel={} ({err}); reverting to shared pipelines",
                                    targets.gles_downlevel
                                );
                                self.stage_pipelines.cells_override = None;
                            }
                            Ok((module, pipe)) => {
                                if let Some(ov) = self.stage_pipelines.cells_override.as_mut() {
                                    if targets.gles_downlevel {
                                        ov.gles_module = Some(module);
                                    } else {
                                        ov.desktop_module = Some(module);
                                    }
                                    ov.pipelines.insert(targets, pipe);
                                    return;
                                }
                            }
                        }
                    }
                    Err(e) => {
                        log::warn!(
                            "glyph-compose: hot-reloaded shader could not be re-lowered for gles_downlevel={} ({e}); reverting to shared pipelines",
                            targets.gles_downlevel
                        );
                        self.stage_pipelines.cells_override = None;
                    }
                }
            } else {
                let cache = self.stage_pipelines.pipeline_cache.as_ref();
                if let Some(ov) = self.stage_pipelines.cells_override.as_mut() {
                    let module = if targets.gles_downlevel {
                        ov.gles_module.as_ref().expect("checked above")
                    } else {
                        ov.desktop_module.as_ref().expect("checked above")
                    };
                    let label = format!("glyph-compose derived override {:?}", targets.pipe_mode);
                    let shared = lock_or_recover(&self.shared_pipelines);
                    let pipe =
                        shared.build_pipeline_with_module(device, module, targets, &label, cache);
                    ov.pipelines.insert(targets, pipe);
                    return;
                }
            }
        }
        let mut shared = lock_or_recover(&self.shared_pipelines);
        let _ = shared.pipeline(device, targets, self.stage_pipelines.cache());
    }

    /// Build the normal pipeline set for `format` (first render to it).
    pub(super) fn ensure_pipelines(&mut self, device: &wgpu::Device, format: wgpu::TextureFormat) {
        self.ensure_keys(device, format, &NORMAL_SET);
    }

    /// Build whichever of `keys` `format` lacks (debug variants are built on first use).
    pub(super) fn ensure_keys(
        &mut self,
        device: &wgpu::Device,
        format: wgpu::TextureFormat,
        keys: &[PipeKey],
    ) {
        let have = self.stage_pipelines.by_format.get(&format);
        let missing: Vec<PipeKey> = keys
            .iter()
            .copied()
            .filter(|k| have.is_none_or(|p| !p.0.contains_key(k)))
            .collect();
        if missing.is_empty() {
            return;
        }
        let factory = self.stage_pipelines.factory(device);
        let built: Vec<(PipeKey, wgpu::RenderPipeline)> = missing
            .into_iter()
            .map(|k| {
                (
                    k,
                    factory.build(k, self.stage_pipelines.module(k.kind), format),
                )
            })
            .collect();
        self.stage_pipelines
            .by_format
            .entry(format)
            .or_default()
            .0
            .extend(built);
    }
}
