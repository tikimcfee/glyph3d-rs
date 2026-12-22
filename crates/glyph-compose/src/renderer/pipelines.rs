//! Render pipelines per colour format and variant, and the persistent `wgpu::PipelineCache`.
//!
//! Every pipeline is keyed by [`PipeKey`] (shader kind × [`PipeMode`]) inside one colour
//! format's [`Pipelines`]. The normal set (shapes, cells, quad, quad popup) is built when a
//! format is first rendered; the debug variants (additive overdraw, always-on-top overlay
//! outlines) only when a debug overlay first asks for them. A WGSL hot-reload rebuilds every
//! key of the reloaded kind, in every format, so a variant can never run a stale module.
//!
//! The pipeline cache (Vulkan `VkPipelineCache`; `wgpu 30` advertises no `PIPELINE_CACHE` on
//! Metal, where this is a no-op) lives at `<cache dir>/glyph3d/stage-<adapter key>`, is read
//! once at start-up, and is written only by [`save_pipeline_cache`] (explicit, atomic rename,
//! owner-only permissions on Unix).

use std::collections::HashMap;
use std::path::{Path, PathBuf};

use glyph_field::{FieldLayouts, FieldTargets, PipeMode as FieldPipeMode};
use glyph_field_derived::DERIVED_SLOT_VERTEX_LAYOUT;
use glyph_port::StageShaderKind;

use crate::batch::{CellInstance, ShapeInstance};

use super::STAGE_DEPTH_FORMAT;

/// How a pipeline blends and tests depth.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub(super) enum PipeMode {
    /// Premultiplied alpha, depth write on, reverse-Z `GreaterEqual`.
    Normal,
    /// Premultiplied alpha, depth tested but not written (unclipped popups).
    NoDepthWrite,
    /// Debug overdraw heat: additive `One`/`One`, depth neither tested nor written.
    Overdraw,
    /// Debug outlines: premultiplied alpha, always on top (no depth test or write).
    Overlay,
}

/// Internal pipeline shader kind for non-unified `DrawUniform` stage shaders
/// (`Shapes`, `CellsCached`, `Quad`, `QuadNv12`). Unified analytic/emoji/sprite text uses
/// `DerivedPipelines`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub(super) enum PipeKind {
    Shapes,
    CellsCached,
    Quad,
    QuadNv12,
}

impl PipeKind {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Shapes => "shapes",
            Self::CellsCached => "cells_cached",
            Self::Quad => "quad",
            Self::QuadNv12 => "quad_nv12",
        }
    }

    pub const fn from_stage(kind: StageShaderKind) -> Option<Self> {
        match kind {
            StageShaderKind::Shapes => Some(Self::Shapes),
            StageShaderKind::Quad => Some(Self::Quad),
            StageShaderKind::Cells => None,
        }
    }
}

/// One pipeline's identity inside a colour format's [`Pipelines`].
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub(super) struct PipeKey {
    pub kind: PipeKind,
    pub mode: PipeMode,
}

impl PipeKey {
    pub const fn new(kind: PipeKind, mode: PipeMode) -> Self {
        Self { kind, mode }
    }
}

/// The normal set every rendered format needs (`CellsCached` is built lazily on first
/// [`crate::GlyphRenderMode::CachedAtlas`] render so desktop `AnalyticSlug` builds zero cache
/// pipelines).
pub(super) const NORMAL_SET: [PipeKey; 3] = [
    PipeKey::new(PipeKind::Shapes, PipeMode::Normal),
    PipeKey::new(PipeKind::Quad, PipeMode::Normal),
    PipeKey::new(PipeKind::Quad, PipeMode::NoDepthWrite),
];

/// Cached-atlas pipeline key built lazily only when `GlyphRenderMode::CachedAtlas` is requested.
pub(super) const CACHED_KEY: PipeKey = PipeKey::new(PipeKind::CellsCached, PipeMode::Normal);

/// Cached-atlas overdraw pipeline key built lazily only when both `CachedAtlas` and overdraw run.
pub(super) const OVERDRAW_CACHED_KEY: PipeKey =
    PipeKey::new(PipeKind::CellsCached, PipeMode::Overdraw);

/// The additive overdraw variants (popups share the quad one; cached-atlas variant is lazy).
pub(super) const OVERDRAW_SET: [PipeKey; 2] = [
    PipeKey::new(PipeKind::Shapes, PipeMode::Overdraw),
    PipeKey::new(PipeKind::Quad, PipeMode::Overdraw),
];

/// The always-on-top outline pipeline for debug overlays.
pub(super) const OVERLAY_KEY: PipeKey = PipeKey::new(PipeKind::Shapes, PipeMode::Overlay);

/// 2-plane NV12 quad pipelines built lazily on first render referencing an NV12 texture.
pub(super) const NV12_NORMAL_SET: [PipeKey; 2] = [
    PipeKey::new(PipeKind::QuadNv12, PipeMode::Normal),
    PipeKey::new(PipeKind::QuadNv12, PipeMode::NoDepthWrite),
];

/// Additive overdraw variant for 2-plane NV12 quads (lazy).
pub(super) const NV12_OVERDRAW_KEY: PipeKey = PipeKey::new(PipeKind::QuadNv12, PipeMode::Overdraw);

/// One colour format's pipelines.
#[derive(Default)]
pub(super) struct Pipelines(pub HashMap<PipeKey, wgpu::RenderPipeline>);

impl Pipelines {
    /// The pipeline for `key`.
    ///
    /// # Panics
    /// When `key` was never built for this format (`StageCompositor::ensure_pipelines` builds
    /// every key a frame's flags need before encoding).
    pub fn get(&self, kind: PipeKind, mode: PipeMode) -> &wgpu::RenderPipeline {
        let key = PipeKey::new(kind, mode);
        self.0
            .get(&key)
            .unwrap_or_else(|| panic!("glyph-compose: pipeline {key:?} not built"))
    }
}

const SHAPE_ATTRS: [wgpu::VertexAttribute; 5] = wgpu::vertex_attr_array![
    0 => Float32x4, 1 => Float32x4, 2 => Float32x4, 3 => Float32x4, 4 => Uint32
];
const CELL_ATTRS: [wgpu::VertexAttribute; 5] = wgpu::vertex_attr_array![
    0 => Float32x4, 1 => Uint32, 2 => Uint32, 3 => Uint32, 4 => Float32
];

/// Builds pipelines with the compositor's layouts and (optional) pipeline cache.
pub(super) struct PipelineFactory<'a> {
    pub device: &'a wgpu::Device,
    pub cache: Option<&'a wgpu::PipelineCache>,
    pub shapes_layout: &'a wgpu::PipelineLayout,
    pub quad_layout: &'a wgpu::PipelineLayout,
    pub quad_nv12_layout: &'a wgpu::PipelineLayout,
}

impl PipelineFactory<'_> {
    /// Build `key`'s pipeline from `module` for colour `format`.
    pub fn build(
        &self,
        key: PipeKey,
        module: &wgpu::ShaderModule,
        format: wgpu::TextureFormat,
    ) -> wgpu::RenderPipeline {
        let (vs, fs) = match key.kind {
            PipeKind::Shapes => super::reload::entry_points(StageShaderKind::Shapes),
            PipeKind::CellsCached => ("vs_cell_cached", "fs_cell_cached"),
            PipeKind::Quad => super::reload::entry_points(StageShaderKind::Quad),
            PipeKind::QuadNv12 => ("vs_quad_nv12", "fs_quad_nv12"),
        };
        let (layout, instance) = match key.kind {
            PipeKind::Shapes => (
                self.shapes_layout,
                Some(wgpu::VertexBufferLayout {
                    array_stride: std::mem::size_of::<ShapeInstance>() as u64,
                    step_mode: wgpu::VertexStepMode::Instance,
                    attributes: &SHAPE_ATTRS,
                }),
            ),
            PipeKind::CellsCached => (
                self.quad_layout,
                Some(wgpu::VertexBufferLayout {
                    array_stride: std::mem::size_of::<CellInstance>() as u64,
                    step_mode: wgpu::VertexStepMode::Instance,
                    attributes: &CELL_ATTRS,
                }),
            ),
            PipeKind::Quad => (self.quad_layout, None),
            PipeKind::QuadNv12 => (self.quad_nv12_layout, None),
        };
        let buffers: Vec<Option<wgpu::VertexBufferLayout<'_>>> =
            instance.into_iter().map(Some).collect();
        let (blend, depth_write, depth_compare) = match key.mode {
            PipeMode::Normal => (
                wgpu::BlendState::PREMULTIPLIED_ALPHA_BLENDING,
                true,
                wgpu::CompareFunction::GreaterEqual,
            ),
            PipeMode::NoDepthWrite => (
                wgpu::BlendState::PREMULTIPLIED_ALPHA_BLENDING,
                false,
                wgpu::CompareFunction::GreaterEqual,
            ),
            PipeMode::Overdraw => {
                let add = wgpu::BlendComponent {
                    src_factor: wgpu::BlendFactor::One,
                    dst_factor: wgpu::BlendFactor::One,
                    operation: wgpu::BlendOperation::Add,
                };
                (
                    wgpu::BlendState {
                        color: add,
                        alpha: add,
                    },
                    false,
                    wgpu::CompareFunction::Always,
                )
            }
            PipeMode::Overlay => (
                wgpu::BlendState::PREMULTIPLIED_ALPHA_BLENDING,
                false,
                wgpu::CompareFunction::Always,
            ),
        };
        let label = format!("glyph-compose {} {:?}", key.kind.as_str(), key.mode);
        self.device
            .create_render_pipeline(&wgpu::RenderPipelineDescriptor {
                label: Some(&label),
                layout: Some(layout),
                vertex: wgpu::VertexState {
                    module,
                    entry_point: Some(vs),
                    compilation_options: Default::default(),
                    buffers: &buffers,
                },
                fragment: Some(wgpu::FragmentState {
                    module,
                    entry_point: Some(fs),
                    compilation_options: Default::default(),
                    targets: &[Some(wgpu::ColorTargetState {
                        format,
                        blend: Some(blend),
                        write_mask: wgpu::ColorWrites::ALL,
                    })],
                }),
                primitive: wgpu::PrimitiveState {
                    topology: wgpu::PrimitiveTopology::TriangleList,
                    cull_mode: None,
                    ..Default::default()
                },
                depth_stencil: Some(wgpu::DepthStencilState {
                    format: STAGE_DEPTH_FORMAT,
                    depth_write_enabled: Some(depth_write),
                    depth_compare: Some(depth_compare),
                    stencil: Default::default(),
                    bias: Default::default(),
                }),
                multisample: wgpu::MultisampleState::default(),
                multiview_mask: None,
                cache: self.cache,
            })
    }

    /// Build a hot-reloaded unified `glyph_field_derived` pipeline for `targets` from a custom
    /// WGSL module (`StageCompositor::reload_shader(StageShaderKind::Cells, ...)`).
    pub fn build_derived_override(
        &self,
        layouts: &FieldLayouts,
        module: &wgpu::ShaderModule,
        targets: FieldTargets,
    ) -> wgpu::RenderPipeline {
        let (layout, vertex_buffers): (
            &wgpu::PipelineLayout,
            &[Option<wgpu::VertexBufferLayout<'_>>],
        ) = if targets.gles_downlevel {
            (
                &layouts.gles_pipeline_layout,
                &[Some(DERIVED_SLOT_VERTEX_LAYOUT)],
            )
        } else {
            let desktop = layouts
                .desktop
                .as_ref()
                .expect("desktop glyph pipeline requires storage-buffer layouts");
            (&desktop.pipeline_layout, &[])
        };
        let blend = match targets.pipe_mode {
            FieldPipeMode::Normal => Some(wgpu::BlendState::PREMULTIPLIED_ALPHA_BLENDING),
            FieldPipeMode::Overdraw => {
                let add = wgpu::BlendComponent {
                    src_factor: wgpu::BlendFactor::One,
                    dst_factor: wgpu::BlendFactor::One,
                    operation: wgpu::BlendOperation::Add,
                };
                Some(wgpu::BlendState {
                    color: add,
                    alpha: add,
                })
            }
            FieldPipeMode::Mask => None,
        };
        let depth_stencil = match (targets.pipe_mode, targets.depth_format) {
            (FieldPipeMode::Normal, Some(format)) => Some(wgpu::DepthStencilState {
                format,
                depth_write_enabled: Some(true),
                depth_compare: Some(wgpu::CompareFunction::GreaterEqual),
                stencil: Default::default(),
                bias: Default::default(),
            }),
            (FieldPipeMode::Overdraw, Some(format)) => Some(wgpu::DepthStencilState {
                format,
                depth_write_enabled: Some(false),
                depth_compare: Some(wgpu::CompareFunction::Always),
                stencil: Default::default(),
                bias: Default::default(),
            }),
            _ => None,
        };
        let label = format!("glyph-compose derived override {:?}", targets.pipe_mode);
        self.device
            .create_render_pipeline(&wgpu::RenderPipelineDescriptor {
                label: Some(&label),
                layout: Some(layout),
                vertex: wgpu::VertexState {
                    module,
                    entry_point: Some("vs_main"),
                    compilation_options: Default::default(),
                    buffers: vertex_buffers,
                },
                fragment: Some(wgpu::FragmentState {
                    module,
                    entry_point: Some("fs_main"),
                    compilation_options: Default::default(),
                    targets: &[Some(wgpu::ColorTargetState {
                        format: targets.color_format,
                        blend,
                        write_mask: wgpu::ColorWrites::ALL,
                    })],
                }),
                primitive: wgpu::PrimitiveState {
                    topology: wgpu::PrimitiveTopology::TriangleList,
                    cull_mode: None,
                    ..Default::default()
                },
                depth_stencil,
                multisample: wgpu::MultisampleState {
                    count: targets.sample_count,
                    ..Default::default()
                },
                multiview_mask: None,
                cache: self.cache,
            })
    }
}

// ── Persistent pipeline cache ───────────────────────────────────────────────

/// Upper bound on a persisted pipeline cache file read from disk (64 MiB).
const MAX_PIPELINE_CACHE_BYTES: u64 = 64 * 1024 * 1024;

static PCACHE_TMP_SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

/// `$XDG_CACHE_HOME/glyph3d`, else `~/Library/Caches/glyph3d` (macOS) or `~/.cache/glyph3d`.
/// Returns `None` when neither `XDG_CACHE_HOME` nor `HOME` is set (never falls back to shared `/tmp`).
fn pipeline_cache_dir() -> Option<PathBuf> {
    if let Some(dir) = std::env::var_os("XDG_CACHE_HOME").filter(|d| !d.is_empty()) {
        return Some(PathBuf::from(dir).join("glyph3d"));
    }
    let home = std::env::var_os("HOME")
        .filter(|h| !h.is_empty())
        .map(PathBuf::from)?;
    if cfg!(target_os = "macos") {
        Some(home.join("Library/Caches/glyph3d"))
    } else {
        Some(home.join(".cache/glyph3d"))
    }
}

fn verify_private_cache_dir(dir: &Path) -> std::io::Result<()> {
    let meta = std::fs::symlink_metadata(dir)?;
    if meta.file_type().is_symlink() || !meta.is_dir() {
        return Err(std::io::Error::new(
            std::io::ErrorKind::PermissionDenied,
            format!(
                "pipeline cache dir {} is not a real directory",
                dir.display()
            ),
        ));
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::{MetadataExt as _, PermissionsExt as _};
        // SAFETY: `libc::geteuid` takes no arguments and is always safe on Unix.
        let euid = unsafe { libc::geteuid() };
        if meta.uid() != euid || (meta.permissions().mode() & 0o022) != 0 {
            return Err(std::io::Error::new(
                std::io::ErrorKind::PermissionDenied,
                format!(
                    "pipeline cache dir {} has untrusted owner/mode",
                    dir.display()
                ),
            ));
        }
    }
    Ok(())
}

fn read_trusted_cache_file(path: &Path) -> Option<Vec<u8>> {
    use std::io::Read as _;
    let parent = path.parent()?;
    verify_private_cache_dir(parent).ok()?;
    let mut opts = std::fs::OpenOptions::new();
    opts.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt as _;
        opts.custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK);
    }
    let file = opts.open(path).ok()?;
    let meta = file.metadata().ok()?;
    if !meta.is_file() || meta.len() > MAX_PIPELINE_CACHE_BYTES {
        return None;
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::{MetadataExt as _, PermissionsExt as _};
        // SAFETY: `libc::geteuid` takes no arguments and is always safe on Unix.
        let euid = unsafe { libc::geteuid() };
        if meta.uid() != euid || (meta.permissions().mode() & 0o022) != 0 {
            return None;
        }
    }
    let mut buf = Vec::with_capacity((meta.len() as usize).min(1024 * 1024));
    file.take(MAX_PIPELINE_CACHE_BYTES + 1)
        .read_to_end(&mut buf)
        .ok()?;
    (buf.len() as u64 <= MAX_PIPELINE_CACHE_BYTES).then_some(buf)
}

/// Open the persisted stage pipeline cache when the device has `PIPELINE_CACHE` (else `None`,
/// at zero cost). Skipped in unit tests so tests never read or mutate the developer's `~/.cache`.
pub(super) fn open_pipeline_cache(
    device: &wgpu::Device,
    adapter: &wgpu::Adapter,
) -> Option<(wgpu::PipelineCache, PathBuf)> {
    if cfg!(test) || !device.features().contains(wgpu::Features::PIPELINE_CACHE) {
        return None;
    }
    let key = wgpu::util::pipeline_cache_key(&adapter.get_info())?;
    let path = pipeline_cache_dir()?.join(format!("stage-{key}"));
    let data = read_trusted_cache_file(&path);
    // SAFETY: `create_pipeline_cache` is unsafe because `data` must come from a previous
    // `PipelineCache::get_data` on a compatible adapter. The cache dir and file are verified
    // `euid`-owned, non-symlink, and not group/world-writable; the filename is keyed by
    // `pipeline_cache_key`; and `fallback: true` makes wgpu/Vulkan validate the header and start
    // empty instead of failing when bytes are stale, truncated or foreign.
    let cache = unsafe {
        device.create_pipeline_cache(&wgpu::PipelineCacheDescriptor {
            label: Some("glyph-compose stage pipeline cache"),
            data: data.as_deref(),
            fallback: true,
        })
    };
    Some((cache, path))
}

/// Write `cache`'s current bytes to `path` atomically (`<path>.tmp.<pid>.<seq>` created with
/// `O_CREAT | O_EXCL | O_NOFOLLOW` and `0o600`, then rename), the directory verified owner-only
/// (`0o700`) on Unix. Nothing is written when the cache has no data. Safe to call any number of
/// times.
///
/// # Errors
/// The I/O error that stopped the write (the temporary file is removed).
pub(super) fn save_pipeline_cache(cache: &wgpu::PipelineCache, path: &Path) -> std::io::Result<()> {
    match cache.get_data() {
        Some(bytes) if !bytes.is_empty() => write_private_atomic(path, &bytes),
        _ => Ok(()),
    }
}

/// Atomically replace `path` with `bytes`, owner-only on Unix (`create_new` + `O_NOFOLLOW`).
pub(super) fn write_private_atomic(path: &Path, bytes: &[u8]) -> std::io::Result<()> {
    use std::io::Write as _;
    if let Some(parent) = path.parent() {
        if !parent.as_os_str().is_empty() {
            if std::fs::symlink_metadata(parent).is_err() {
                let mut builder = std::fs::DirBuilder::new();
                builder.recursive(true);
                #[cfg(unix)]
                {
                    use std::os::unix::fs::DirBuilderExt as _;
                    builder.mode(0o700);
                }
                builder.create(parent)?;
            }
            verify_private_cache_dir(parent)?;
        }
    }
    if let Ok(meta) = std::fs::symlink_metadata(path) {
        if meta.file_type().is_symlink() || !meta.is_file() {
            return Err(std::io::Error::new(
                std::io::ErrorKind::PermissionDenied,
                format!("refusing to overwrite non-regular cache {}", path.display()),
            ));
        }
    }
    let seq = PCACHE_TMP_SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let mut tmp_name = path.as_os_str().to_owned();
    tmp_name.push(format!(".tmp.{}.{seq}", std::process::id()));
    let tmp = PathBuf::from(tmp_name);
    let result = (|| {
        let mut opts = std::fs::OpenOptions::new();
        opts.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt as _;
            opts.mode(0o600).custom_flags(libc::O_NOFOLLOW);
        }
        let mut file = opts.open(&tmp)?;
        file.write_all(bytes)?;
        file.sync_all()?;
        drop(file);
        std::fs::rename(&tmp, path)
    })();
    if result.is_err() {
        let _ = std::fs::remove_file(&tmp);
    }
    result
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn private_atomic_write_replaces_the_file_and_leaves_no_temporary() {
        let dir = std::env::temp_dir().join(format!(
            "glyph-compose-pcache-{}-{:?}",
            std::process::id(),
            std::thread::current().id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        let path = dir.join("nested").join("stage-test");
        write_private_atomic(&path, b"first").expect("first write");
        write_private_atomic(&path, b"second").expect("second write");
        assert_eq!(std::fs::read(&path).expect("read back"), b"second");
        let leftovers: Vec<_> = std::fs::read_dir(path.parent().expect("parent"))
            .expect("list")
            .filter_map(Result::ok)
            .map(|e| e.file_name())
            .filter(|n| n.to_string_lossy().contains(".tmp."))
            .collect();
        assert!(leftovers.is_empty(), "{leftovers:?}");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            let file_mode = std::fs::metadata(&path).expect("meta").permissions().mode();
            assert_eq!(file_mode & 0o777, 0o600, "{file_mode:o}");
            let dir_mode = std::fs::metadata(path.parent().expect("parent"))
                .expect("meta")
                .permissions()
                .mode();
            assert_eq!(dir_mode & 0o777, 0o700, "{dir_mode:o}");
        }
        std::fs::remove_dir_all(&dir).expect("cleanup");
    }
}
