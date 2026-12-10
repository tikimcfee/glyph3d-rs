//! egui host for the terminal wall's flat panels (`crates/wall-ui/src/panels/`).
//!
//! Modelled on `native/src/windowed/{ui,app,state}.rs` and built for an
//! on-demand window: when no panel draws anything, [`WallUi`] skips the GPU
//! pass, drops repaint requests, and short-circuits window events at O(1) cost.
//!
//! ## Three-call lifecycle
//! 1. [`WallUi::on_window_event`] — feed winit events to egui first and learn
//!    whether egui consumed the event, wants the keyboard or pointer, or wants
//!    a redraw.
//! 2. [`WallUi::run`] — run one egui UI pass over a closure taking `&egui::Context`
//!    (matching `out/wall-port/briefs/P-panels.md`'s panel contract) and get back
//!    a [`UiFrame`] with optional [`PaintedUi`], focus flags, and `repaint_after`.
//! 3. [`WallUi::paint`] — paint a [`PaintedUi`] over the wall's scene into the
//!    same surface `TextureView` (`LoadOp::Load`, no depth attachment).
//!
//! ## Offscreen `Rgba8Unorm` UI layer & panel-rect compositing
//! [`egui_wgpu::Renderer`] renders into a persistent offscreen `Rgba8Unorm`
//! texture using its preferred perceptual sRGB gamma shader
//! (`fs_main_gamma_framebuffer`, premultiplied alpha). `UiCompositor` then
//! composites ONLY the disjoint bounding rects of active UI primitives onto
//! the wall's surface (`wall_ui_composite.wgsl`), decoding premultiplied sRGB
//! to linear with the exact IEC 61966-2-1 EOTF on sRGB targets.
//!
//! That gives three wins at once:
//! - Proper perceptual sRGB alpha blending inside `egui` (fixing linear-blend
//!   dark-panel ghosting and unlocking translucent panels / future effects).
//! - On reused frames ([`WallUi::reuse_ready`] + [`WallUi::paint_reused`]):
//!   zero `ctx.run_ui`, zero tessellation, zero primitive cloning, zero
//!   `update_buffers` uploads, and zero `egui` GPU passes — only a 1-pass
//!   composite over the ~15 % of screen tiles covered by open panels.
//! - A clean per-quad GPU seam (`UiQuadGpu::params`) for future UI layer
//!   animations, fades, and shader effects.

use std::path::PathBuf;
use std::time::Duration;

use bytemuck::{Pod, Zeroable};
use glam::Vec2;
use winit::event::{MouseButton, WindowEvent};
use winit::keyboard::{Key, KeyCode, ModifiersState, NamedKey, PhysicalKey};
use winit::window::Window;

use glyph_config::WallSettings;

/// Offscreen texture format used by `egui_wgpu::Renderer`: non-sRGB `Rgba8Unorm`
/// so `egui-wgpu` uses `fs_main_gamma_framebuffer` (perceptual sRGB blending).
const OFFSCREEN_UI_FORMAT: wgpu::TextureFormat = wgpu::TextureFormat::Rgba8Unorm;

/// Per-instance quad for `wall_ui_composite.wgsl` (48 bytes).
#[repr(C)]
#[derive(Clone, Copy, Debug, PartialEq, Pod, Zeroable)]
pub(crate) struct UiQuadGpu {
    /// Destination rect in normalized `[0..1]` viewport coords (`x0, y0, x1, y1`, y-down).
    pub dst_rect: [f32; 4],
    /// Source UV rect in normalized `[0..1]` offscreen texture coords (`u0, v0, u1, v1`).
    pub uv_rect: [f32; 4],
    /// `x = opacity` (`1.0` default); `yzw` reserved for future UI layer effects.
    pub params: [f32; 4],
}

/// Integer physical-pixel rectangle (`x0 < x1`, `y0 < y1`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct PxRect {
    x0: u32,
    y0: u32,
    x1: u32,
    y1: u32,
}

impl PxRect {
    fn new(x0: u32, y0: u32, x1: u32, y1: u32) -> Option<Self> {
        (x0 < x1 && y0 < y1).then_some(Self { x0, y0, x1, y1 })
    }

    fn area(self) -> u64 {
        u64::from(self.x1 - self.x0) * u64::from(self.y1 - self.y0)
    }

    fn intersects(self, other: Self) -> bool {
        self.x0 < other.x1 && other.x0 < self.x1 && self.y0 < other.y1 && other.y0 < self.y1
    }

    fn touches_within(self, other: Self, pad: u32) -> bool {
        self.x0 <= other.x1.saturating_add(pad)
            && other.x0 <= self.x1.saturating_add(pad)
            && self.y0 <= other.y1.saturating_add(pad)
            && other.y0 <= self.y1.saturating_add(pad)
    }

    fn union(self, other: Self) -> Self {
        Self {
            x0: self.x0.min(other.x0),
            y0: self.y0.min(other.y0),
            x1: self.x1.max(other.x1),
            y1: self.y1.max(other.y1),
        }
    }

    /// Subtract `cut` from `self`, emitting up to 4 strictly disjoint strips
    /// covering `self \ cut`.
    fn subtract(self, cut: Self, out: &mut Vec<Self>) {
        if !self.intersects(cut) {
            out.push(self);
            return;
        }
        let ix0 = self.x0.max(cut.x0);
        let iy0 = self.y0.max(cut.y0);
        let ix1 = self.x1.min(cut.x1);
        let iy1 = self.y1.min(cut.y1);
        // Top strip
        if let Some(r) = Self::new(self.x0, self.y0, self.x1, iy0) {
            out.push(r);
        }
        // Bottom strip
        if let Some(r) = Self::new(self.x0, iy1, self.x1, self.y1) {
            out.push(r);
        }
        // Left strip (between iy0 and iy1)
        if let Some(r) = Self::new(self.x0, iy0, ix0, iy1) {
            out.push(r);
        }
        // Right strip (between iy0 and iy1)
        if let Some(r) = Self::new(ix1, iy0, self.x1, iy1) {
            out.push(r);
        }
    }
}

/// Collapse a list of pixel rects into a small, strictly pairwise-disjoint set
/// covering every pixel of every input rect exactly once (never double-blending
/// semi-transparent UI edges and avoiding fullscreen overdraw over empty canvas).
fn build_disjoint_rects(raw: &[PxRect], width: u32, height: u32) -> Vec<PxRect> {
    if raw.is_empty() || width == 0 || height == 0 {
        return Vec::new();
    }
    const MERGE_PAD: u32 = 8;
    const MAX_MERGE_WASTE: u64 = 128 * 128;

    // 1) Greedily cluster touching/overlapping rects when merging doesn't waste
    //    large canvas area (prevents an L-shaped sidebar + topbar from collapsing
    //    into one fullscreen box).
    let mut clusters: Vec<PxRect> = Vec::with_capacity(raw.len().min(16));
    for &rect in raw {
        let mut cur = rect;
        loop {
            let mut merged_idx = None;
            for (i, &existing) in clusters.iter().enumerate() {
                if cur.touches_within(existing, MERGE_PAD) {
                    let u = cur.union(existing);
                    let overlap = if cur.intersects(existing) {
                        let ox = cur.x1.min(existing.x1) - cur.x0.max(existing.x0);
                        let oy = cur.y1.min(existing.y1) - cur.y0.max(existing.y0);
                        u64::from(ox) * u64::from(oy)
                    } else {
                        0
                    };
                    let covered = cur.area() + existing.area() - overlap;
                    if u.area().saturating_sub(covered) <= MAX_MERGE_WASTE {
                        cur = u;
                        merged_idx = Some(i);
                        break;
                    }
                }
            }
            if let Some(idx) = merged_idx {
                clusters.swap_remove(idx);
            } else {
                break;
            }
        }
        clusters.push(cur);
    }

    // 2) Guarantee strict pairwise disjointness by subtracting already-accepted
    //    rects from each new cluster.
    let mut accepted: Vec<PxRect> = Vec::with_capacity(clusters.len());
    let mut pending: Vec<PxRect> = Vec::new();
    let mut next_pending: Vec<PxRect> = Vec::new();
    for cand in clusters {
        pending.clear();
        pending.push(cand);
        for &acc in &accepted {
            next_pending.clear();
            for p in pending.drain(..) {
                p.subtract(acc, &mut next_pending);
            }
            std::mem::swap(&mut pending, &mut next_pending);
            if pending.is_empty() {
                break;
            }
        }
        accepted.append(&mut pending);
    }

    // Safety cap for pathological fragmented scenes: fall back to overall bbox.
    if accepted.len() > 64 {
        let bbox = accepted
            .iter()
            .copied()
            .reduce(PxRect::union)
            .unwrap_or(PxRect {
                x0: 0,
                y0: 0,
                x1: width,
                y1: height,
            });
        return vec![bbox];
    }
    accepted
}

/// Extract strictly disjoint [`UiQuadGpu`] instances covering every drawn
/// primitive in `clipped` at `size_in_pixels` and `pixels_per_point`.
pub(crate) fn extract_ui_quads(
    clipped: &[egui::ClippedPrimitive],
    size_in_pixels: [u32; 2],
    pixels_per_point: f32,
    opacity: f32,
) -> Vec<UiQuadGpu> {
    let [w, h] = size_in_pixels;
    if w == 0 || h == 0 || clipped.is_empty() || pixels_per_point <= 0.0 {
        return Vec::new();
    }
    let wf = w as f32;
    let hf = h as f32;
    let mut raw = Vec::with_capacity(clipped.len());
    for prim in clipped {
        let clip = prim.clip_rect;
        if !clip.is_positive() {
            continue;
        }
        let bounds = match &prim.primitive {
            egui::epaint::Primitive::Mesh(mesh) => {
                if mesh.vertices.is_empty() || mesh.indices.is_empty() {
                    continue;
                }
                let mut min_x = f32::INFINITY;
                let mut min_y = f32::INFINITY;
                let mut max_x = f32::NEG_INFINITY;
                let mut max_y = f32::NEG_INFINITY;
                for v in &mesh.vertices {
                    min_x = min_x.min(v.pos.x);
                    min_y = min_y.min(v.pos.y);
                    max_x = max_x.max(v.pos.x);
                    max_y = max_y.max(v.pos.y);
                }
                egui::Rect::from_min_max(egui::pos2(min_x, min_y), egui::pos2(max_x, max_y))
                    .intersect(clip)
            }
            egui::epaint::Primitive::Callback(_) => clip,
        };
        if !bounds.is_positive() {
            continue;
        }
        let x0 =
            ((bounds.min.x * pixels_per_point).floor() as i64 - 1).clamp(0, i64::from(w)) as u32;
        let y0 =
            ((bounds.min.y * pixels_per_point).floor() as i64 - 1).clamp(0, i64::from(h)) as u32;
        let x1 =
            ((bounds.max.x * pixels_per_point).ceil() as i64 + 1).clamp(0, i64::from(w)) as u32;
        let y1 =
            ((bounds.max.y * pixels_per_point).ceil() as i64 + 1).clamp(0, i64::from(h)) as u32;
        if let Some(r) = PxRect::new(x0, y0, x1, y1) {
            raw.push(r);
        }
    }
    let disjoint = build_disjoint_rects(&raw, w, h);
    disjoint
        .into_iter()
        .map(|r| {
            let rect = [
                r.x0 as f32 / wf,
                r.y0 as f32 / hf,
                r.x1 as f32 / wf,
                r.y1 as f32 / hf,
            ];
            UiQuadGpu {
                dst_rect: rect,
                uv_rect: rect,
                params: [opacity, 0.0, 0.0, 0.0],
            }
        })
        .collect()
}

struct UiOffscreen {
    _texture: wgpu::Texture,
    view: wgpu::TextureView,
    bind_group: wgpu::BindGroup,
    size: [u32; 2],
    populated: bool,
}

/// Persistent offscreen `Rgba8Unorm` UI texture and disjoint-rect compositor.
pub(crate) struct UiCompositor {
    pipeline: wgpu::RenderPipeline,
    pipeline_with_depth: wgpu::RenderPipeline,
    bgl: wgpu::BindGroupLayout,
    sampler: wgpu::Sampler,
    offscreen: Option<UiOffscreen>,
    quad_buf: wgpu::Buffer,
    quad_cap: usize,
    quad_count: u32,
    layer_opacity: f32,
}

impl UiCompositor {
    pub fn new(device: &wgpu::Device, target_format: wgpu::TextureFormat) -> Self {
        let shader = device.create_shader_module(wgpu::ShaderModuleDescriptor {
            label: Some("wall_ui_composite.wgsl"),
            source: wgpu::ShaderSource::Wgsl(
                include_str!("../shaders/wall_ui_composite.wgsl").into(),
            ),
        });
        let bgl = device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
            label: Some("wall ui composite bgl"),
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
        let layout = device.create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
            label: Some("wall ui composite layout"),
            bind_group_layouts: &[Some(&bgl)],
            immediate_size: 0,
        });
        let fs_entry = if target_format.is_srgb() {
            "fs_main_srgb"
        } else {
            "fs_main_gamma"
        };
        const QUAD_ATTRS: [wgpu::VertexAttribute; 3] = wgpu::vertex_attr_array![
            0 => Float32x4,
            1 => Float32x4,
            2 => Float32x4,
        ];
        let make_pipeline =
            |label: &'static str, depth_stencil: Option<wgpu::DepthStencilState>| {
                device.create_render_pipeline(&wgpu::RenderPipelineDescriptor {
                    label: Some(label),
                    layout: Some(&layout),
                    vertex: wgpu::VertexState {
                        module: &shader,
                        entry_point: Some("vs_main"),
                        compilation_options: wgpu::PipelineCompilationOptions::default(),
                        buffers: &[Some(wgpu::VertexBufferLayout {
                            array_stride: std::mem::size_of::<UiQuadGpu>() as wgpu::BufferAddress,
                            step_mode: wgpu::VertexStepMode::Instance,
                            attributes: &QUAD_ATTRS,
                        })],
                    },
                    primitive: wgpu::PrimitiveState {
                        topology: wgpu::PrimitiveTopology::TriangleList,
                        ..Default::default()
                    },
                    depth_stencil,
                    multisample: wgpu::MultisampleState::default(),
                    fragment: Some(wgpu::FragmentState {
                        module: &shader,
                        entry_point: Some(fs_entry),
                        compilation_options: wgpu::PipelineCompilationOptions::default(),
                        targets: &[Some(wgpu::ColorTargetState {
                            format: target_format,
                            blend: Some(wgpu::BlendState::PREMULTIPLIED_ALPHA_BLENDING),
                            write_mask: wgpu::ColorWrites::ALL,
                        })],
                    }),
                    multiview_mask: None,
                    cache: None,
                })
            };
        let pipeline = make_pipeline("wall ui composite pipeline", None);
        let pipeline_with_depth = make_pipeline(
            "wall ui composite pipeline (depth)",
            Some(wgpu::DepthStencilState {
                format: wall_render::renderer::WALL_DEPTH_FORMAT,
                depth_write_enabled: Some(false),
                depth_compare: Some(wgpu::CompareFunction::Always),
                stencil: wgpu::StencilState::default(),
                bias: wgpu::DepthBiasState::default(),
            }),
        );
        let sampler = device.create_sampler(&wgpu::SamplerDescriptor {
            label: Some("wall ui composite sampler"),
            mag_filter: wgpu::FilterMode::Linear,
            min_filter: wgpu::FilterMode::Linear,
            mipmap_filter: wgpu::MipmapFilterMode::Nearest,
            address_mode_u: wgpu::AddressMode::ClampToEdge,
            address_mode_v: wgpu::AddressMode::ClampToEdge,
            ..Default::default()
        });
        let quad_cap = 16usize;
        let quad_buf = device.create_buffer(&wgpu::BufferDescriptor {
            label: Some("wall ui composite quads"),
            size: (quad_cap * std::mem::size_of::<UiQuadGpu>()) as u64,
            usage: wgpu::BufferUsages::VERTEX | wgpu::BufferUsages::COPY_DST,
            mapped_at_creation: false,
        });
        Self {
            pipeline,
            pipeline_with_depth,
            bgl,
            sampler,
            offscreen: None,
            quad_buf,
            quad_cap,
            quad_count: 0,
            layer_opacity: 1.0,
        }
    }

    pub fn ensure_offscreen(
        &mut self,
        device: &wgpu::Device,
        size: [u32; 2],
    ) -> &wgpu::TextureView {
        let size = [size[0].max(1), size[1].max(1)];
        let need_alloc = self.offscreen.as_ref().is_none_or(|o| o.size != size);
        if need_alloc {
            let texture = device.create_texture(&wgpu::TextureDescriptor {
                label: Some("wall egui offscreen rgba8"),
                size: wgpu::Extent3d {
                    width: size[0],
                    height: size[1],
                    depth_or_array_layers: 1,
                },
                mip_level_count: 1,
                sample_count: 1,
                dimension: wgpu::TextureDimension::D2,
                format: OFFSCREEN_UI_FORMAT,
                usage: wgpu::TextureUsages::RENDER_ATTACHMENT
                    | wgpu::TextureUsages::TEXTURE_BINDING,
                view_formats: &[],
            });
            let view = texture.create_view(&wgpu::TextureViewDescriptor::default());
            let bind_group = device.create_bind_group(&wgpu::BindGroupDescriptor {
                label: Some("wall ui composite bg"),
                layout: &self.bgl,
                entries: &[
                    wgpu::BindGroupEntry {
                        binding: 0,
                        resource: wgpu::BindingResource::TextureView(&view),
                    },
                    wgpu::BindGroupEntry {
                        binding: 1,
                        resource: wgpu::BindingResource::Sampler(&self.sampler),
                    },
                ],
            });
            self.offscreen = Some(UiOffscreen {
                _texture: texture,
                view,
                bind_group,
                size,
                populated: false,
            });
        }
        &self.offscreen.as_ref().expect("allocated above").view
    }

    pub fn upload_quads(
        &mut self,
        device: &wgpu::Device,
        queue: &wgpu::Queue,
        quads: &[UiQuadGpu],
    ) {
        if quads.len() > self.quad_cap {
            self.quad_cap = quads.len().next_power_of_two();
            self.quad_buf = device.create_buffer(&wgpu::BufferDescriptor {
                label: Some("wall ui composite quads"),
                size: (self.quad_cap * std::mem::size_of::<UiQuadGpu>()) as u64,
                usage: wgpu::BufferUsages::VERTEX | wgpu::BufferUsages::COPY_DST,
                mapped_at_creation: false,
            });
        }
        if !quads.is_empty() {
            queue.write_buffer(&self.quad_buf, 0, bytemuck::cast_slice(quads));
        }
        self.quad_count = quads.len() as u32;
    }

    pub fn mark_populated(&mut self, populated: bool) {
        if let Some(o) = &mut self.offscreen {
            o.populated = populated;
        }
        if !populated {
            self.quad_count = 0;
        }
    }

    pub fn has_frame_at(&self, viewport: (u32, u32)) -> bool {
        let want = [viewport.0.max(1), viewport.1.max(1)];
        self.quad_count > 0
            && self
                .offscreen
                .as_ref()
                .is_some_and(|o| o.populated && o.size == want)
    }

    pub fn composite(&self, encoder: &mut wgpu::CommandEncoder, color_view: &wgpu::TextureView) {
        let Some(off) = self.offscreen.as_ref().filter(|o| o.populated) else {
            return;
        };
        if self.quad_count == 0 {
            return;
        }
        let mut pass = encoder.begin_render_pass(&wgpu::RenderPassDescriptor {
            label: Some("wall ui composite pass"),
            color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                view: color_view,
                resolve_target: None,
                ops: wgpu::Operations {
                    load: wgpu::LoadOp::Load,
                    store: wgpu::StoreOp::Store,
                },
                depth_slice: None,
            })],
            depth_stencil_attachment: None,
            ..Default::default()
        });
        pass.set_pipeline(&self.pipeline);
        pass.set_bind_group(0, &off.bind_group, &[]);
        pass.set_vertex_buffer(0, self.quad_buf.slice(..));
        pass.draw(0..6, 0..self.quad_count);
    }

    /// Record the cached UI quads directly into the caller's main wall render pass
    /// (which has a [`WALL_DEPTH_FORMAT`] depth attachment), avoiding a second
    /// swapchain `LoadOp::Load` pass on TBDR GPUs.
    pub fn record_into_depth_pass<'a>(&'a self, pass: &mut wgpu::RenderPass<'a>) {
        let Some(off) = self.offscreen.as_ref().filter(|o| o.populated) else {
            return;
        };
        if self.quad_count == 0 {
            return;
        }
        pass.set_pipeline(&self.pipeline_with_depth);
        pass.set_bind_group(0, &off.bind_group, &[]);
        pass.set_vertex_buffer(0, self.quad_buf.slice(..));
        pass.draw(0..6, 0..self.quad_count);
    }
}

use wall_render::renderer::UploadStats;

/// Threshold above which egui's `ViewportOutput::repaint_delay` means "idle, do not repaint".
const IDLE_REPAINT_THRESHOLD: Duration = Duration::from_secs(60 * 60 * 24);

fn extract_repaint_after(
    has_shapes: bool,
    viewport_output: &std::collections::BTreeMap<egui::ViewportId, egui::ViewportOutput>,
) -> Option<Duration> {
    if !has_shapes {
        return None;
    }
    viewport_output
        .get(&egui::ViewportId::ROOT)
        .map(|v| v.repaint_delay)
        .filter(|d| *d < IDLE_REPAINT_THRESHOLD)
}

/// Outcome of feeding one winit [`WindowEvent`] to [`WallUi::on_window_event`].
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct UiEventOutcome {
    /// True when egui consumed this event (do not forward to the wall canvas or terminals).
    pub consumed: bool,
    /// True when egui wants keyboard input this frame (focused input or modal panel).
    pub wants_keyboard: bool,
    /// True when egui wants pointer input this frame (hovering a panel or mid-drag).
    pub wants_pointer: bool,
    /// True when egui needs a redraw in response to this event.
    pub repaint: bool,
}

/// Prepared tessellated UI ready for [`WallUi::paint`].
///
/// Always pass back to [`WallUi::paint`] (or drop only after draining
/// `textures_delta`); `WallUi::paint` drains `textures_delta` on the first call
/// so the same `PaintedUi` may safely be painted a second time (e.g. into a
/// `GLYPH_WALL_SHOT` capture target).
pub struct PaintedUi {
    clipped: Vec<egui::ClippedPrimitive>,
    textures_delta: egui::TexturesDelta,
    screen: egui_wgpu::ScreenDescriptor,
}

impl PaintedUi {
    /// Number of clipped draw primitives in this frame.
    pub fn primitive_count(&self) -> usize {
        self.clipped.len()
    }
}

/// Output of one UI frame from [`WallUi::run`].
pub struct UiFrame {
    /// Prepared GPU payload for [`WallUi::paint`], or `None` when nothing drew
    /// and no texture updates are pending (zero GPU pass).
    pub painted: Option<PaintedUi>,
    /// True when egui wants keyboard input after laying out this frame.
    pub wants_keyboard: bool,
    /// True when egui wants pointer input after laying out this frame.
    pub wants_pointer: bool,
    /// Requested delay until the next repaint (`Some(Duration::ZERO)` = next
    /// frame immediately; `Some(d)` = wake after `d`; `None` = sleep until input).
    pub repaint_after: Option<Duration>,
}

/// egui host for the wall window: context, winit event bridge, offscreen
/// `Rgba8Unorm` `egui-wgpu` painter, and panel-rect swapchain compositor.
pub struct WallUi {
    ctx: egui::Context,
    state: egui_winit::State,
    renderer: egui_wgpu::Renderer,
    compositor: UiCompositor,
    /// Whether the most recent `run` drew any shapes (when false, window events
    /// short-circuit with zero repaint requests and zero consumption).
    active: bool,
    /// Texture ids scheduled for deletion after the previous frame's `queue.submit`.
    pending_free: Vec<egui::TextureId>,
    /// Metadata from the last run, paired with the cached offscreen UI texture
    /// painted again by [`Self::reuse_ready`] + [`Self::paint_reused`].
    kept: Option<KeptUi>,
    /// The modifiers held, as winit last reported them (off macOS `egui_winit`
    /// is shown others: [`for_egui_winit`]).
    mods: ModifiersState,
}

/// Metadata kept alongside the cached offscreen `egui` texture for zero-upload
/// frame reuse.
struct KeptUi {
    size_in_pixels: [u32; 2],
    wants_keyboard: bool,
    wants_pointer: bool,
}

impl WallUi {
    /// Construct a styled [`WallUi`] targeting `surface_format` (typically sRGB).
    pub fn new(
        device: &wgpu::Device,
        window: &Window,
        surface_format: wgpu::TextureFormat,
    ) -> Self {
        let ctx = egui::Context::default();
        configure_wall_context(&ctx, &glyph_config::settings().wall);

        let state = egui_winit::State::new(
            ctx.clone(),
            egui::ViewportId::ROOT,
            window,
            Some(window.scale_factor() as f32),
            None,
            Some(device.limits().max_texture_dimension_2d as usize),
        );
        // Render egui into an offscreen non-sRGB `Rgba8Unorm` texture so
        // egui-wgpu uses its preferred `fs_main_gamma_framebuffer` shader
        // (proper perceptual sRGB alpha blending), then composite only the
        // disjoint active panel rects onto `surface_format`.
        let renderer = egui_wgpu::Renderer::new(
            device,
            OFFSCREEN_UI_FORMAT,
            egui_wgpu::RendererOptions::default(),
        );
        let compositor = UiCompositor::new(device, surface_format);
        Self {
            ctx,
            state,
            renderer,
            compositor,
            active: false,
            pending_free: Vec::new(),
            kept: None,
            mods: ModifiersState::empty(),
        }
    }

    /// Global opacity multiplier applied by the UI compositor (`1.0` default).
    pub fn layer_opacity(&self) -> f32 {
        self.compositor.layer_opacity
    }

    /// Set the compositor's global opacity multiplier (`0.0..=1.0`) for UI
    /// layer fades/effects without re-running `egui`.
    pub fn set_layer_opacity(&mut self, opacity: f32) {
        self.compositor.layer_opacity = opacity.clamp(0.0, 1.0);
    }

    /// Mark the cached offscreen UI layer empty (e.g., when all panels close).
    pub fn clear_offscreen(&mut self) {
        self.compositor.mark_populated(false);
        self.kept = None;
    }

    /// True if the previous UI frame drew any panels (so callers can skip
    /// [`Self::run`] altogether once all panels are closed and cleared).
    pub fn is_active(&self) -> bool {
        self.active
    }

    /// Access the underlying egui context (e.g. for tests or external styling).
    /// Round floating panels and menus by the wall's `cornerRadius` (px):
    /// panels at `px + 2`, menus at `px - 1` (7 and 4 at the default 5, what
    /// they were before the knob). A no-op while it is already so.
    pub fn set_corner_radius(&self, px: f64) {
        let r = px.clamp(0.0, 30.0).round() as u8;
        let window = egui::CornerRadius::same(r.saturating_add(2));
        let menu = egui::CornerRadius::same(r.saturating_sub(1));
        let style = self.ctx.global_style();
        let v = &style.visuals;
        if v.window_corner_radius == window && v.menu_corner_radius == menu {
            return;
        }
        self.ctx.all_styles_mut(|s| {
            s.visuals.window_corner_radius = window;
            s.visuals.menu_corner_radius = menu;
        });
    }

    pub fn context(&self) -> &egui::Context {
        &self.ctx
    }

    /// Surrender focus from any currently focused egui widget (e.g. when the user
    /// clicks on the wall canvas or a global navigation chord blurs panel search).
    pub fn surrender_focus(&self) {
        if let Some(id) = self.ctx.memory(|m| m.focused()) {
            self.ctx.memory_mut(|m| m.surrender_focus(id));
        }
    }

    /// True if scripted or window events are queued in `RawInput` awaiting [`Self::run`].
    pub fn has_pending_input(&self) -> bool {
        !self.state.egui_input().events.is_empty()
    }

    /// Whether the queued input needs a run of the UI. Pointer motion and wheel
    /// scrolling over the canvas (`over_ui` false) do not: the wheel went to the
    /// canvas and is dropped here, and only the latest pointer position is kept
    /// for the next run. Anything else, or anything over the UI, does.
    pub fn input_needs_run(&mut self, over_ui: bool) -> bool {
        // A move to where the pointer already is tells egui nothing (a scripted
        // wheel moves it there first), and would cost a run and a repaint after it.
        let at = self.ctx.input(|i| i.pointer.latest_pos());
        let events = &mut self.state.egui_input_mut().events;
        events.retain(|e| !matches!(e, egui::Event::PointerMoved(p) if Some(*p) == at));
        if events.is_empty() {
            return false;
        }
        let canvas_only = events.iter().all(|e| {
            matches!(
                e,
                egui::Event::PointerMoved(_)
                    | egui::Event::MouseWheel { .. }
                    | egui::Event::Zoom(_)
            )
        });
        if over_ui || !canvas_only {
            return true;
        }
        let last = events.iter().rev().find_map(|e| match e {
            egui::Event::PointerMoved(p) => Some(*p),
            _ => None,
        });
        events.clear();
        events.extend(last.map(egui::Event::PointerMoved));
        false
    }

    /// Check whether the cached offscreen UI texture can be composited again
    /// at `viewport` without running `egui`, cloning meshes, or uploading GPU
    /// buffers. Returns `Some((wants_keyboard, wants_pointer))` on a hit.
    pub fn reuse_ready(&self, viewport: (u32, u32)) -> Option<(bool, bool)> {
        let kept = self.kept.as_ref()?;
        let want = [viewport.0.max(1), viewport.1.max(1)];
        if kept.size_in_pixels != want || !self.compositor.has_frame_at(viewport) {
            return None;
        }
        Some((kept.wants_keyboard, kept.wants_pointer))
    }

    /// Composite the cached offscreen UI texture over `color_view` using only
    /// the disjoint active panel rects (zero CPU clone, zero `update_buffers`,
    /// zero `egui` pass).
    pub fn paint_reused(&self, encoder: &mut wgpu::CommandEncoder, color_view: &wgpu::TextureView) {
        self.compositor.composite(encoder, color_view);
    }

    /// Whether the offscreen UI texture holds a populated frame at `viewport`.
    pub fn has_offscreen_frame(&self, viewport: (u32, u32)) -> bool {
        self.compositor.has_frame_at(viewport)
    }

    /// Composite the current offscreen UI layer onto `color_view` (used both
    /// on reused frames and for `app.shot` / `GLYPH_WALL_SHOT` captures).
    pub fn composite(&self, encoder: &mut wgpu::CommandEncoder, color_view: &wgpu::TextureView) {
        self.compositor.composite(encoder, color_view);
    }

    /// Synchronize modifier state for scripted input (`egui` 0.34 carries `modifiers` per event).
    pub fn set_script_modifiers(&mut self, _modifiers: egui::Modifiers) {}

    /// Queue a scripted pointer move in logical window points.
    pub fn push_script_pointer_moved(&mut self, pos: egui::Pos2) {
        self.state
            .egui_input_mut()
            .events
            .push(egui::Event::PointerMoved(pos));
    }

    /// Queue a scripted pointer button press or release in logical window points.
    pub fn push_script_pointer_button(
        &mut self,
        pos: egui::Pos2,
        button: egui::PointerButton,
        pressed: bool,
        modifiers: egui::Modifiers,
    ) {
        self.state
            .egui_input_mut()
            .events
            .push(egui::Event::PointerButton {
                pos,
                button,
                pressed,
                modifiers,
            });
    }

    /// Queue a scripted wheel scroll in logical point deltas (`+y` = scroll up).
    pub fn push_script_wheel(
        &mut self,
        pos: egui::Pos2,
        delta: egui::Vec2,
        modifiers: egui::Modifiers,
    ) {
        let raw = self.state.egui_input_mut();
        raw.events.push(egui::Event::PointerMoved(pos));
        raw.events.push(egui::Event::MouseWheel {
            unit: egui::MouseWheelUnit::Point,
            delta,
            modifiers,
            phase: egui::TouchPhase::Move,
        });
    }

    /// Queue a scripted key press or release (and `Event::Text` on non-chord presses).
    pub fn push_script_key(
        &mut self,
        key: Option<egui::Key>,
        pressed: bool,
        modifiers: egui::Modifiers,
        text: Option<&str>,
    ) {
        let raw = self.state.egui_input_mut();
        if let Some(k) = key {
            raw.events.push(egui::Event::Key {
                key: k,
                physical_key: Some(k),
                pressed,
                repeat: false,
                modifiers,
            });
        }
        if pressed && !modifiers.command && !modifiers.mac_cmd && !modifiers.ctrl {
            if let Some(t) = text.filter(|s| !s.is_empty()) {
                raw.events.push(egui::Event::Text(t.to_owned()));
            }
        }
    }

    /// Apply pending font/image texture uploads and frees when a surface-free UI pass
    /// runs without calling [`Self::paint`].
    pub fn sync_textures_only(
        &mut self,
        device: &wgpu::Device,
        queue: &wgpu::Queue,
        painted: &mut PaintedUi,
    ) {
        for id in self.pending_free.drain(..) {
            self.renderer.free_texture(&id);
        }
        for (id, image_deltas) in painted.textures_delta.set.drain() {
            for image_delta in image_deltas {
                self.renderer
                    .update_texture(device, queue, id, &image_delta);
            }
        }
        self.pending_free
            .extend(painted.textures_delta.free.drain());
    }
    /// The system clipboard's text, through the window's own clipboard
    /// (`smithay-clipboard` on Wayland, where a fresh `arboard` speaks only
    /// X11 and fails; `arboard` elsewhere).
    pub fn clipboard_text(&mut self) -> Option<String> {
        self.state.clipboard_text()
    }

    /// Put text on the system clipboard, through the same door.
    pub fn set_clipboard_text(&mut self, text: String) {
        self.state.set_clipboard_text(text);
    }

    /// **Call 1 of 3:** feed a winit [`WindowEvent`] to egui first.
    ///
    /// When no panel was open on the last frame (`!self.is_active()`), this
    /// short-circuits without pushing pointer/key events or requesting repaints,
    /// forwarding only `ScaleFactorChanged` (so DPI changes are never lost) and
    /// modifier and focus changes (so a panel that opens with a key already held,
    /// or let go meanwhile, sees the keys as they are: `keep_latest_state_events`).
    pub fn on_window_event(&mut self, window: &Window, event: &WindowEvent) -> UiEventOutcome {
        // Never feed `RedrawRequested` into `egui_winit`: `egui_winit` always replies
        // `repaint: true` for it, which would re-arm `window.request_redraw()` on every
        // frame and spin an idle window at display refresh rate whenever any chrome is active.
        if matches!(event, WindowEvent::RedrawRequested) {
            return UiEventOutcome::default();
        }
        match event {
            WindowEvent::ModifiersChanged(m) => self.mods = m.state(),
            // A window that loses focus may never hear its keys go up (winit and
            // egui_winit forget them too).
            WindowEvent::Focused(false) => self.mods = ModifiersState::empty(),
            _ => {}
        }
        if !self.active {
            match event {
                WindowEvent::ScaleFactorChanged { .. } => {
                    let _ = self.state.on_window_event(window, event);
                }
                WindowEvent::ModifiersChanged(_) | WindowEvent::Focused(_) => {
                    let _ = self.forward(window, event);
                    keep_latest_state_events(&mut self.state.egui_input_mut().events);
                }
                _ => {}
            }
            return UiEventOutcome::default();
        }
        let resp = self.forward(window, event);
        UiEventOutcome {
            consumed: resp.consumed,
            wants_keyboard: self.ctx.egui_wants_keyboard_input(),
            wants_pointer: self.ctx.egui_wants_pointer_input(),
            repaint: resp.repaint,
        }
    }

    /// Hand `event` to `egui_winit`. Off macOS it is shown Super in Ctrl's place
    /// ([`for_egui_winit`]) and the events it pushes get the real modifiers back
    /// ([`restore_command_mods`]).
    fn forward(&mut self, window: &Window, event: &WindowEvent) -> egui_winit::EventResponse {
        if cfg!(target_os = "macos") {
            return self.state.on_window_event(window, event);
        }
        let from = self.state.egui_input_mut().events.len();
        let resp = match event {
            WindowEvent::ModifiersChanged(m) => {
                let shown = WindowEvent::ModifiersChanged(for_egui_winit(m.state()).into());
                self.state.on_window_event(window, &shown)
            }
            _ => self.state.on_window_event(window, event),
        };
        restore_command_mods(&mut self.state.egui_input_mut().events, from, self.mods);
        resp
    }

    /// **Call 2 of 3:** run one frame of UI given a closure over `&egui::Context`.
    ///
    /// Returns `painted: None` and `repaint_after: None` when the closure emits
    /// no shapes and no textures changed, so the caller pays no GPU pass and
    /// can sleep in `ControlFlow::Wait`.
    pub fn run(
        &mut self,
        window: &Window,
        viewport: (u32, u32),
        mut build_ui: impl FnMut(&egui::Context),
    ) -> UiFrame {
        let raw_input = self.state.take_egui_input(window);
        let ctx = self.ctx.clone();
        let full_output = ctx.run_ui(raw_input, |root_ui| {
            build_ui(root_ui.ctx());
        });

        let egui::FullOutput {
            platform_output,
            textures_delta,
            shapes,
            pixels_per_point,
            viewport_output,
        } = full_output;

        self.state.handle_platform_output(window, platform_output);
        if !self.state.allow_ime() {
            // Keep window IME enabled for terminals even after an egui `TextEdit`
            // surrenders focus and `egui-winit` toggles `set_ime_allowed(false)`.
            window.set_ime_allowed(true);
        }

        let has_shapes = !shapes.is_empty();
        self.active = has_shapes;

        let repaint_after = extract_repaint_after(has_shapes, &viewport_output);

        let wants_keyboard = has_shapes && self.ctx.egui_wants_keyboard_input();
        let wants_pointer = has_shapes && self.ctx.egui_wants_pointer_input();

        let clipped = if has_shapes {
            self.ctx.tessellate(shapes, pixels_per_point)
        } else {
            Vec::new()
        };

        let needs_gpu = !clipped.is_empty()
            || !textures_delta.set.is_empty()
            || !textures_delta.free.is_empty()
            || !self.pending_free.is_empty();

        self.kept = has_shapes.then_some(KeptUi {
            size_in_pixels: [viewport.0.max(1), viewport.1.max(1)],
            wants_keyboard,
            wants_pointer,
        });
        let painted = if needs_gpu {
            Some(PaintedUi {
                clipped,
                textures_delta,
                screen: egui_wgpu::ScreenDescriptor {
                    size_in_pixels: [viewport.0.max(1), viewport.1.max(1)],
                    pixels_per_point,
                },
            })
        } else {
            // `textures_delta` is empty here, so dropping it cannot assert.
            None
        };

        UiFrame {
            painted,
            wants_keyboard,
            wants_pointer,
            repaint_after,
        }
    }

    /// Render `painted` into the persistent offscreen `Rgba8Unorm` UI texture and
    /// upload its disjoint panel quads, without touching the swapchain color target.
    /// Follow with [`Self::record_composite_into_pass`] inside the main wall pass.
    pub fn prepare_offscreen(
        &mut self,
        device: &wgpu::Device,
        queue: &wgpu::Queue,
        encoder: &mut wgpu::CommandEncoder,
        painted: &mut PaintedUi,
    ) -> bool {
        // Free textures deferred from the previous submitted frame.
        for id in self.pending_free.drain(..) {
            self.renderer.free_texture(&id);
        }

        for (id, image_deltas) in painted.textures_delta.set.drain() {
            for image_delta in image_deltas {
                self.renderer
                    .update_texture(device, queue, id, &image_delta);
            }
        }
        self.pending_free
            .extend(painted.textures_delta.free.drain());

        if painted.clipped.is_empty() {
            self.compositor.mark_populated(false);
            return false;
        }

        let quads = extract_ui_quads(
            &painted.clipped,
            painted.screen.size_in_pixels,
            painted.screen.pixels_per_point,
            self.compositor.layer_opacity,
        );
        if quads.is_empty() {
            self.compositor.mark_populated(false);
            return false;
        }

        let user_cmds =
            self.renderer
                .update_buffers(device, queue, encoder, &painted.clipped, &painted.screen);
        if !user_cmds.is_empty() {
            queue.submit(user_cmds);
        }

        {
            let offscreen_view = self
                .compositor
                .ensure_offscreen(device, painted.screen.size_in_pixels);
            let pass = encoder.begin_render_pass(&wgpu::RenderPassDescriptor {
                label: Some("wall egui offscreen pass"),
                color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                    view: offscreen_view,
                    resolve_target: None,
                    ops: wgpu::Operations {
                        load: wgpu::LoadOp::Clear(wgpu::Color::TRANSPARENT),
                        store: wgpu::StoreOp::Store,
                    },
                    depth_slice: None,
                })],
                depth_stencil_attachment: None,
                ..Default::default()
            });
            self.renderer.render(
                &mut pass.forget_lifetime(),
                &painted.clipped,
                &painted.screen,
            );
        }

        self.compositor.upload_quads(device, queue, &quads);
        self.compositor.mark_populated(true);
        true
    }

    /// Composite the cached offscreen UI quads directly into the main wall render
    /// pass (single swapchain pass, zero `LoadOp::Load` on TBDR GPUs).
    pub fn record_composite_into_pass<'a>(&'a self, pass: &mut wgpu::RenderPass<'a>) {
        self.compositor.record_into_depth_pass(pass);
    }

    /// **Call 3 of 3:** paint a prepared [`PaintedUi`] over the wall's scene into
    /// `color_view` (`LoadOp::Load`, no depth attachment).
    ///
    /// Skips the render pass completely when `painted.clipped` is empty (still
    /// applying/deferring any texture deltas cleanly). Safe to call a second time
    /// on the same `PaintedUi` (e.g. into a `GLYPH_WALL_SHOT` offscreen target).
    pub fn paint(
        &mut self,
        device: &wgpu::Device,
        queue: &wgpu::Queue,
        encoder: &mut wgpu::CommandEncoder,
        color_view: &wgpu::TextureView,
        painted: &mut PaintedUi,
    ) {
        if self.prepare_offscreen(device, queue, encoder, painted) {
            self.compositor.composite(encoder, color_view);
        }
    }
}

/// One headless egui pass for a test that draws to no GPU.
///
/// A pass hands back the textures it changed (`FullOutput::textures_delta`: the whole font
/// atlas on a context's first pass, and again whenever a new glyph lands in it). A renderer
/// uploads them. A test that only lays out and reads rects has nowhere to put them, and
/// epaint 0.36's `TexturesDelta` asserts in debug builds that every delta was applied or
/// cleared before it drops: `cargo test` without `--release` died there in every test that
/// let a pass's output fall out of scope (2026-11-27; the release profile, which the gates
/// run, compiles the assertion out, which is how it went unseen). So the deltas are cleared
/// here, on purpose and in one place. A test that DOES paint (the offscreen panel proofs)
/// calls `Context::run_ui` itself and drains them into its renderer.
pub fn headless_pass(
    ctx: &egui::Context,
    raw: egui::RawInput,
    run_ui: impl FnMut(&mut egui::Ui),
) -> egui::FullOutput {
    let mut full = ctx.run_ui(raw, run_ui);
    full.textures_delta.clear();
    full
}

/// Convert normalized sRGB `[r, g, b, a]` (`0.0..=1.0`, from `[wall]` config) into [`egui::Color32`].
pub fn color32_from_srgb(rgba: [f32; 4]) -> egui::Color32 {
    let ch = |v: f32| (v.clamp(0.0, 1.0) * 255.0).round() as u8;
    egui::Color32::from_rgba_unmultiplied(ch(rgba[0]), ch(rgba[1]), ch(rgba[2]), ch(rgba[3]))
}

/// Convert a winit [`MouseButton`] into [`egui::PointerButton`].
pub fn winit_button_to_egui(button: MouseButton) -> Option<egui::PointerButton> {
    match button {
        MouseButton::Left => Some(egui::PointerButton::Primary),
        MouseButton::Right => Some(egui::PointerButton::Secondary),
        MouseButton::Middle => Some(egui::PointerButton::Middle),
        MouseButton::Back => Some(egui::PointerButton::Extra1),
        MouseButton::Forward => Some(egui::PointerButton::Extra2),
        MouseButton::Other(_) => None,
    }
}

/// Convert winit [`ModifiersState`] into [`egui::Modifiers`] as the Mac has
/// them, on every platform: Super is `⌘` (`mac_cmd` and `command`), and Ctrl
/// is only Ctrl. The wall keeps one set of keys everywhere (`wall_core::chord`).
pub fn winit_mods_to_egui(mods: ModifiersState) -> egui::Modifiers {
    egui::Modifiers {
        alt: mods.alt_key(),
        ctrl: mods.control_key(),
        shift: mods.shift_key(),
        mac_cmd: mods.super_key(),
        command: mods.super_key(),
    }
}

/// The modifiers `egui_winit` is told of, off macOS. It takes Ctrl as the
/// command key there (cut, copy, paste, and whether a key types text), so
/// Super stands in Ctrl's place: `Super+C` copies and `Ctrl+C` does not, as on
/// the Mac. [`restore_command_mods`] then puts the real modifiers back on the
/// events it pushed.
fn for_egui_winit(mods: ModifiersState) -> ModifiersState {
    let mut m = mods;
    m.set(ModifiersState::CONTROL, mods.super_key());
    m.remove(ModifiersState::SUPER);
    m
}

/// While no panel draws, [`WallUi::on_window_event`] still hands `egui_winit`
/// every modifier and focus change (so neither it nor egui is left holding a
/// key let go meanwhile), and nothing else. Keep the queue bounded however long
/// the panels stay closed: a blur (`WindowFocused(false)`, which makes egui
/// forget every held key) supersedes everything before it and is kept; after
/// it, only the newest `ModifiersChanged` and `WindowFocused(true)` are.
fn keep_latest_state_events(events: &mut Vec<egui::Event>) {
    if let Some(blur) = events
        .iter()
        .rposition(|ev| matches!(ev, egui::Event::WindowFocused(false)))
    {
        events.drain(..blur);
    }
    let (mut seen_mods, mut seen_focus) = (false, false);
    let mut kept: Vec<egui::Event> = events
        .drain(..)
        .rev()
        .filter(|ev| match ev {
            egui::Event::ModifiersChanged(_) => !std::mem::replace(&mut seen_mods, true),
            egui::Event::WindowFocused(true) => !std::mem::replace(&mut seen_focus, true),
            _ => true,
        })
        .collect();
    kept.reverse();
    *events = kept;
}

/// Rewrite the events `egui_winit` pushed from `events[from..]` with the Mac's
/// modifiers for `real` ([`winit_mods_to_egui`]), and drop the text a key typed
/// while Ctrl or Super was held: `egui_winit` (shown Super in Ctrl's place by
/// [`for_egui_winit`]) cannot tell real Ctrl was a command, and a command key
/// never types.
fn restore_command_mods(events: &mut Vec<egui::Event>, from: usize, real: ModifiersState) {
    let mods = winit_mods_to_egui(real);
    let pushed = events.split_off(from.min(events.len()));
    events.extend(pushed.into_iter().filter_map(|mut ev| {
        match &mut ev {
            egui::Event::Key { modifiers, .. }
            | egui::Event::PointerButton { modifiers, .. }
            | egui::Event::MouseWheel { modifiers, .. }
            | egui::Event::ModifiersChanged(modifiers) => *modifiers = mods,
            egui::Event::Text(_) if real.control_key() || real.super_key() => return None,
            _ => {}
        }
        Some(ev)
    }));
}

/// Convert winit [`PhysicalKey`] / [`Key`] into [`egui::Key`] for scripted input.
pub fn winit_key_to_egui(physical: PhysicalKey, logical: &Key) -> Option<egui::Key> {
    if let Key::Named(named) = logical {
        let mapped = match named {
            NamedKey::Enter => Some(egui::Key::Enter),
            NamedKey::Tab => Some(egui::Key::Tab),
            NamedKey::Escape => Some(egui::Key::Escape),
            NamedKey::Space => Some(egui::Key::Space),
            NamedKey::Backspace => Some(egui::Key::Backspace),
            NamedKey::Delete => Some(egui::Key::Delete),
            NamedKey::Insert => Some(egui::Key::Insert),
            NamedKey::Home => Some(egui::Key::Home),
            NamedKey::End => Some(egui::Key::End),
            NamedKey::PageUp => Some(egui::Key::PageUp),
            NamedKey::PageDown => Some(egui::Key::PageDown),
            NamedKey::ArrowUp => Some(egui::Key::ArrowUp),
            NamedKey::ArrowDown => Some(egui::Key::ArrowDown),
            NamedKey::ArrowLeft => Some(egui::Key::ArrowLeft),
            NamedKey::ArrowRight => Some(egui::Key::ArrowRight),
            NamedKey::F1 => Some(egui::Key::F1),
            NamedKey::F2 => Some(egui::Key::F2),
            NamedKey::F3 => Some(egui::Key::F3),
            NamedKey::F4 => Some(egui::Key::F4),
            NamedKey::F5 => Some(egui::Key::F5),
            NamedKey::F6 => Some(egui::Key::F6),
            NamedKey::F7 => Some(egui::Key::F7),
            NamedKey::F8 => Some(egui::Key::F8),
            NamedKey::F9 => Some(egui::Key::F9),
            NamedKey::F10 => Some(egui::Key::F10),
            NamedKey::F11 => Some(egui::Key::F11),
            NamedKey::F12 => Some(egui::Key::F12),
            _ => None,
        };
        if mapped.is_some() {
            return mapped;
        }
    }
    if let PhysicalKey::Code(code) = physical {
        let mapped = match code {
            KeyCode::KeyA => Some(egui::Key::A),
            KeyCode::KeyB => Some(egui::Key::B),
            KeyCode::KeyC => Some(egui::Key::C),
            KeyCode::KeyD => Some(egui::Key::D),
            KeyCode::KeyE => Some(egui::Key::E),
            KeyCode::KeyF => Some(egui::Key::F),
            KeyCode::KeyG => Some(egui::Key::G),
            KeyCode::KeyH => Some(egui::Key::H),
            KeyCode::KeyI => Some(egui::Key::I),
            KeyCode::KeyJ => Some(egui::Key::J),
            KeyCode::KeyK => Some(egui::Key::K),
            KeyCode::KeyL => Some(egui::Key::L),
            KeyCode::KeyM => Some(egui::Key::M),
            KeyCode::KeyN => Some(egui::Key::N),
            KeyCode::KeyO => Some(egui::Key::O),
            KeyCode::KeyP => Some(egui::Key::P),
            KeyCode::KeyQ => Some(egui::Key::Q),
            KeyCode::KeyR => Some(egui::Key::R),
            KeyCode::KeyS => Some(egui::Key::S),
            KeyCode::KeyT => Some(egui::Key::T),
            KeyCode::KeyU => Some(egui::Key::U),
            KeyCode::KeyV => Some(egui::Key::V),
            KeyCode::KeyW => Some(egui::Key::W),
            KeyCode::KeyX => Some(egui::Key::X),
            KeyCode::KeyY => Some(egui::Key::Y),
            KeyCode::KeyZ => Some(egui::Key::Z),
            KeyCode::Digit0 => Some(egui::Key::Num0),
            KeyCode::Digit1 => Some(egui::Key::Num1),
            KeyCode::Digit2 => Some(egui::Key::Num2),
            KeyCode::Digit3 => Some(egui::Key::Num3),
            KeyCode::Digit4 => Some(egui::Key::Num4),
            KeyCode::Digit5 => Some(egui::Key::Num5),
            KeyCode::Digit6 => Some(egui::Key::Num6),
            KeyCode::Digit7 => Some(egui::Key::Num7),
            KeyCode::Digit8 => Some(egui::Key::Num8),
            KeyCode::Digit9 => Some(egui::Key::Num9),
            KeyCode::Slash => Some(egui::Key::Slash),
            KeyCode::Backslash => Some(egui::Key::Backslash),
            KeyCode::Comma => Some(egui::Key::Comma),
            KeyCode::Period => Some(egui::Key::Period),
            KeyCode::Semicolon => Some(egui::Key::Semicolon),
            KeyCode::Quote => Some(egui::Key::Quote),
            KeyCode::BracketLeft => Some(egui::Key::OpenBracket),
            KeyCode::BracketRight => Some(egui::Key::CloseBracket),
            KeyCode::Minus => Some(egui::Key::Minus),
            KeyCode::Equal => Some(egui::Key::Equals),
            KeyCode::Backquote => Some(egui::Key::Backtick),
            _ => None,
        };
        if mapped.is_some() {
            return mapped;
        }
    }
    if let Key::Character(s) = logical {
        return egui::Key::from_name(s.as_str());
    }
    None
}

/// Directory holding the bundled UI and fallback fonts (`Contents/Resources/fonts`
/// inside a macOS `.app` bundle, `<prefix>/share/glyph3d-wall/fonts` on Linux, else
/// `<repo>/assets/fonts`).
fn wall_fonts_dir() -> PathBuf {
    wall_render::glyph_assets::default_fonts_dir()
}

/// Path to the bundled monospace UI font (`fonts/Cousine-Regular.ttf`), resolved
/// through the same bundle -> repo lookup order as [`wall_render::glyph_assets::default_fonts_dir`].
pub fn wall_ui_font_path() -> PathBuf {
    wall_fonts_dir().join("Cousine-Regular.ttf")
}

/// Apply the wall's dark visual theme (sourced from `config/defaults.toml [wall]`)
/// and install the UI fonts once onto `ctx`: monospace is Cousine
/// (`assets/fonts/Cousine-Regular.ttf`) backed by the symbol-complete faces
/// (`MesloLGS-NF-Mono.ttf`, `DejaVuSans.ttf`) of `glyph_font::default_font_chain`;
/// proportional is DejaVu Sans first, then Meslo and Cousine.
/// Also usable in headless panel tests (`egui::Context::default()`).
pub fn configure_wall_context(ctx: &egui::Context, wall: &WallSettings) {
    // The Mac's text-editing keys on every platform, read off the modifiers
    // [`winit_mods_to_egui`] gives (Super is `⌘`).
    ctx.set_os(egui::os::OperatingSystem::Mac);
    install_wall_fonts(ctx);
    apply_wall_style(ctx, wall);
}

/// Set when no bundled wall font could be read: egui's own fonts then lack the keycaps
/// `⇧⌥⌃`, and panels spell them as words (`panels::keycaps_for_fonts`).
static WALL_FONTS_MISSING: std::sync::atomic::AtomicBool =
    std::sync::atomic::AtomicBool::new(false);

/// Whether the wall's fonts failed to load ([`WALL_FONTS_MISSING`]).
pub(crate) fn wall_fonts_missing() -> bool {
    WALL_FONTS_MISSING.load(std::sync::atomic::Ordering::Relaxed)
}

fn install_wall_fonts(ctx: &egui::Context) {
    match wall_font_definitions() {
        Some(fonts) => ctx.set_fonts(fonts),
        None => WALL_FONTS_MISSING.store(true, std::sync::atomic::Ordering::Relaxed),
    }
}

/// The wall's egui fonts, or `None` when no bundled face could be read.
pub(crate) fn wall_font_definitions() -> Option<egui::FontDefinitions> {
    let dir = wall_fonts_dir();
    // Mirrors `glyph_font::default_font_chain`: Cousine primary for crisp ASCII
    // metrics, backed by MesloLGS NF Mono and DejaVu Sans so keycap/modifier
    // glyphs (`⌘`, `⌥`, `⌃`, `⇧`, `↵`, `⌫`, `⇤`, `⇥`, `◫`, `▾`, `▸`) never draw tofu.
    let chain = [
        ("wall_mono", dir.join("Cousine-Regular.ttf")),
        ("wall_meslo", dir.join("MesloLGS-NF-Mono.ttf")),
        ("wall_dejavu", dir.join("DejaVuSans.ttf")),
        ("wall_dejavu_bold", dir.join("DejaVuSans-Bold.ttf")),
        // The UI kit's sans (`crate::kit`): Noto Sans, regular and medium.
        ("kit_sans", dir.join("NotoSans-Regular.ttf")),
        ("kit_sans_medium", dir.join("NotoSans-Medium.ttf")),
    ];
    let mut fonts = egui::FontDefinitions::default();
    let mut loaded = Vec::new();
    for (name, path) in chain {
        match std::fs::read(&path) {
            Ok(bytes) => {
                fonts
                    .font_data
                    .insert(name.to_owned(), egui::FontData::from_owned(bytes).into());
                loaded.push(name.to_owned());
            }
            Err(e) => {
                log::warn!(
                    "wall ui: could not read font {}: {e}; skipping",
                    path.display()
                );
            }
        }
    }
    if loaded.is_empty() {
        return None;
    }
    // Monospace: Cousine, then Meslo and DejaVu for the symbols it lacks.
    // Proportional (every label that names no family): DejaVu Sans first, so
    // panel prose reads as UI text rather than terminal text, then Meslo for
    // the keycap glyphs and Cousine last. Ids, paths, numbers and code ask for
    // monospace explicitly (`FontId::monospace`, `RichText::monospace`).
    let orders: [(egui::FontFamily, [&str; 3]); 2] = [
        (
            egui::FontFamily::Monospace,
            ["wall_mono", "wall_meslo", "wall_dejavu"],
        ),
        (
            egui::FontFamily::Proportional,
            ["wall_dejavu", "wall_meslo", "wall_mono"],
        ),
    ];
    for (family, order) in orders {
        let list = fonts.families.entry(family).or_default();
        let ours = order.iter().filter(|n| loaded.iter().any(|l| l == *n));
        for (idx, name) in ours.enumerate() {
            list.insert(idx, (*name).to_owned());
        }
    }
    // Bold (card titles, `WrapText::bold`): DejaVu Sans Bold, then the proportional chain
    // for what it lacks; without the bold face the family is the proportional chain.
    let mut bold: Vec<String> = ["wall_dejavu_bold"]
        .into_iter()
        .filter(|n| loaded.iter().any(|l| l == n))
        .map(str::to_owned)
        .collect();
    bold.extend(
        fonts.families[&egui::FontFamily::Proportional]
            .iter()
            .cloned(),
    );
    fonts.families.insert(bold_family(), bold);
    // The UI kit: Noto Sans (medium for titles), then the proportional chain for what it
    // lacks; its icons are VS Code's codicons in the Meslo Nerd Font.
    for (family, first) in [
        (kit_family(false), "kit_sans"),
        (kit_family(true), "kit_sans_medium"),
    ] {
        let mut chain: Vec<String> = [first, "kit_sans"]
            .into_iter()
            .filter(|n| loaded.iter().any(|l| l == n))
            .map(str::to_owned)
            .collect();
        chain.dedup();
        chain.extend(
            fonts.families[&egui::FontFamily::Proportional]
                .iter()
                .cloned(),
        );
        fonts.families.insert(family, chain);
    }
    let mut icons: Vec<String> = ["wall_meslo"]
        .into_iter()
        .filter(|n| loaded.iter().any(|l| l == n))
        .map(str::to_owned)
        .collect();
    icons.extend(
        fonts.families[&egui::FontFamily::Proportional]
            .iter()
            .cloned(),
    );
    fonts.families.insert(kit_icon_family(), icons);
    Some(fonts)
}

/// The UI kit's sans family, medium weight or regular ([`wall_font_definitions`]).
/// egui's own proportional family when the wall's fonts didn't load (the named ones then
/// don't exist).
pub(crate) fn kit_family(medium: bool) -> egui::FontFamily {
    if wall_fonts_missing() {
        return egui::FontFamily::Proportional;
    }
    egui::FontFamily::Name(
        if medium {
            "kit_sans_medium"
        } else {
            "kit_sans"
        }
        .into(),
    )
}

/// The family the UI kit draws its icons in (codicons, [`wall_font_definitions`]).
pub(crate) fn kit_icon_family() -> egui::FontFamily {
    if wall_fonts_missing() {
        return egui::FontFamily::Proportional;
    }
    egui::FontFamily::Name("kit_icons".into())
}

/// The family `WrapText::bold` asks for (registered by [`wall_font_definitions`]).
pub(crate) fn bold_family() -> egui::FontFamily {
    egui::FontFamily::Name("wall_bold".into())
}

fn apply_wall_style(ctx: &egui::Context, wall: &WallSettings) {
    let bg_deep = color32_from_srgb([
        wall.paper_background[0],
        wall.paper_background[1],
        wall.paper_background[2],
        1.0,
    ]);
    // Opaque panel fill: on the wall's sRGB surface, hardware alpha blending runs
    // in linear space, where even 4% alpha lets bright terminal ink visibly ghost
    // through a dark panel (same reason `[wall] panel_opacity` defaults to 1.00).
    let bg_panel = color32_from_srgb([
        wall.clear_color[0],
        wall.clear_color[1],
        wall.clear_color[2],
        1.0,
    ]);
    let bg_faint = color32_from_srgb([
        wall.paper_minor_color[0],
        wall.paper_minor_color[1],
        wall.paper_minor_color[2],
        1.0,
    ]);
    let bg_widget = color32_from_srgb([
        wall.paper_major_color[0],
        wall.paper_major_color[1],
        wall.paper_major_color[2],
        1.0,
    ]);
    let accent = color32_from_srgb([
        wall.border_focused_color[0],
        wall.border_focused_color[1],
        wall.border_focused_color[2],
        1.0,
    ]);
    let border_idle = color32_from_srgb([
        wall.border_unfocused_color[0],
        wall.border_unfocused_color[1],
        wall.border_unfocused_color[2],
        1.0,
    ]);
    let accent_fill = egui::Color32::from_rgb(0x16, 0x40, 0x2c);
    let hover_fill = egui::Color32::from_rgb(0x22, 0x29, 0x38);
    let text_primary = egui::Color32::from_rgb(0xd8, 0xde, 0xe9);
    let text_bright = egui::Color32::from_rgb(0xee, 0xf2, 0xf8);

    let mut visuals = egui::Visuals::dark();
    visuals.override_text_color = Some(text_primary);
    visuals.panel_fill = bg_panel;
    visuals.window_fill = bg_panel;
    visuals.window_stroke = egui::Stroke::new(1.0, border_idle);
    visuals.window_corner_radius = egui::CornerRadius::same(4);
    visuals.menu_corner_radius = egui::CornerRadius::same(4);
    visuals.window_shadow = egui::Shadow {
        offset: [0, 4],
        blur: 10,
        spread: 0,
        color: egui::Color32::from_black_alpha(90),
    };
    visuals.faint_bg_color = bg_faint;
    visuals.extreme_bg_color = bg_deep;
    visuals.code_bg_color = bg_widget;
    visuals.hyperlink_color = accent;
    visuals.selection.bg_fill = accent_fill;
    visuals.selection.stroke = egui::Stroke::new(1.0, accent);

    visuals.widgets.noninteractive.bg_fill = bg_panel;
    visuals.widgets.noninteractive.weak_bg_fill = bg_panel;
    visuals.widgets.noninteractive.bg_stroke = egui::Stroke::new(1.0, border_idle);
    visuals.widgets.noninteractive.fg_stroke = egui::Stroke::new(1.0, text_primary);

    visuals.widgets.inactive.bg_fill = bg_widget;
    visuals.widgets.inactive.weak_bg_fill = bg_faint;
    visuals.widgets.inactive.bg_stroke = egui::Stroke::new(1.0, border_idle);
    visuals.widgets.inactive.fg_stroke = egui::Stroke::new(1.0, text_primary);

    visuals.widgets.hovered.bg_fill = hover_fill;
    visuals.widgets.hovered.weak_bg_fill = hover_fill;
    visuals.widgets.hovered.bg_stroke = egui::Stroke::new(1.0, accent);
    visuals.widgets.hovered.fg_stroke = egui::Stroke::new(1.0, text_bright);

    visuals.widgets.active.bg_fill = accent_fill;
    visuals.widgets.active.weak_bg_fill = accent_fill;
    visuals.widgets.active.bg_stroke = egui::Stroke::new(1.0, accent);
    visuals.widgets.active.fg_stroke = egui::Stroke::new(1.0, accent);

    visuals.widgets.open.bg_fill = hover_fill;
    visuals.widgets.open.weak_bg_fill = hover_fill;
    visuals.widgets.open.bg_stroke = egui::Stroke::new(1.0, accent);
    visuals.widgets.open.fg_stroke = egui::Stroke::new(1.0, text_bright);

    ctx.set_visuals(visuals);
}

/// Snapshot of one placed terminal for [`show_debug_hud`].
#[derive(Clone, Debug)]
pub struct HudTerminalInfo<'a> {
    pub id: u64,
    pub title: &'a str,
    pub cols: u16,
    pub rows: u16,
    pub scale: f32,
    pub focused: bool,
}

/// Plain-data snapshot rendered by the built-in debug HUD ([`show_debug_hud`]).
#[derive(Clone, Debug)]
pub struct DebugHudInput<'a> {
    pub camera_zoom: f32,
    pub camera_center: Vec2,
    pub viewport: (u32, u32),
    pub stats: UploadStats,
    pub terminals: &'a [HudTerminalInfo<'a>],
}

/// Built-in wall debug HUD panel (`F1` toggles; `GLYPH_WALL_HUD=1` opens at startup).
///
/// Lists camera zoom/viewport, this frame's [`UploadStats`] from [`wall_render::WallRenderer`],
/// and every placed terminal's id, size, scale, and title.
pub fn show_debug_hud(ctx: &egui::Context, open: &mut bool, input: &DebugHudInput<'_>) {
    if !*open {
        return;
    }
    let wall = &glyph_config::settings().wall;
    let accent = color32_from_srgb([
        wall.border_focused_color[0],
        wall.border_focused_color[1],
        wall.border_focused_color[2],
        1.0,
    ]);
    let muted = egui::Color32::from_rgb(0x8b, 0x95, 0xa7);

    egui::Window::new("Wall Debug HUD")
        .id(egui::Id::new("wall_debug_hud"))
        .open(open)
        .default_pos([16.0, 16.0])
        .resizable(false)
        .collapsible(true)
        .show(ctx, |ui| {
            ui.horizontal(|ui| {
                ui.label(egui::RichText::new("zoom").color(muted));
                ui.label(
                    egui::RichText::new(format!("{:.2} px/u", input.camera_zoom))
                        .monospace()
                        .color(accent)
                        .strong(),
                );
                ui.separator();
                ui.label(egui::RichText::new("center").color(muted));
                ui.label(
                    egui::RichText::new(format!(
                        "({:.1}, {:.1})",
                        input.camera_center.x, input.camera_center.y
                    ))
                    .monospace(),
                );
                ui.separator();
                ui.label(
                    egui::RichText::new(format!("{}x{}", input.viewport.0, input.viewport.1))
                        .monospace()
                        .color(muted),
                );
            });

            ui.horizontal(|ui| {
                ui.label(egui::RichText::new("uploads").color(muted));
                ui.label(
                    egui::RichText::new(format!(
                        "drawn {} | uploaded {} | rows {} | writes {}",
                        input.stats.terminals_drawn,
                        input.stats.terminals_uploaded,
                        input.stats.rows_uploaded,
                        input.stats.write_calls,
                    ))
                    .monospace(),
                );
            });

            ui.separator();

            if input.terminals.is_empty() {
                ui.label(egui::RichText::new("(no terminals)").color(muted));
            } else {
                egui::Grid::new("wall_debug_hud_terminals")
                    .num_columns(4)
                    .spacing([14.0, 4.0])
                    .striped(true)
                    .show(ui, |ui| {
                        ui.label(egui::RichText::new("id").color(muted));
                        ui.label(egui::RichText::new("size").color(muted));
                        ui.label(egui::RichText::new("scale").color(muted));
                        ui.label(egui::RichText::new("title").color(muted));
                        ui.end_row();

                        for t in input.terminals {
                            let id_label = if t.focused {
                                egui::RichText::new(format!("*{}", t.id))
                                    .monospace()
                                    .color(accent)
                                    .strong()
                            } else {
                                egui::RichText::new(format!(" {}", t.id)).monospace()
                            };
                            ui.label(id_label);
                            ui.label(
                                egui::RichText::new(format!("{}x{}", t.cols, t.rows)).monospace(),
                            );
                            ui.label(egui::RichText::new(format!("{:.2}x", t.scale)).monospace());
                            let title = if t.title.is_empty() {
                                egui::RichText::new("(untitled)").color(muted)
                            } else if t.focused {
                                egui::RichText::new(t.title).color(accent)
                            } else {
                                egui::RichText::new(t.title)
                            };
                            ui.label(title);
                            ui.end_row();
                        }
                    });
            }

            ui.add_space(4.0);
            ui.label(egui::RichText::new("F1: toggle HUD").color(muted).small());
        });
}

#[cfg(test)]
mod tests {
    #[test]
    fn super_is_command_and_ctrl_is_only_ctrl_for_egui() {
        use super::{for_egui_winit, restore_command_mods, winit_mods_to_egui};
        use winit::keyboard::ModifiersState as M;

        let sup = winit_mods_to_egui(M::SUPER);
        assert!(sup.mac_cmd && sup.command && !sup.ctrl);
        let ctrl = winit_mods_to_egui(M::CONTROL);
        assert!(ctrl.ctrl && !ctrl.command && !ctrl.mac_cmd);

        // egui_winit (which takes Ctrl as command off macOS) is shown Super as Ctrl,
        // and real Ctrl not at all.
        assert_eq!(for_egui_winit(M::SUPER | M::SHIFT), M::CONTROL | M::SHIFT);
        assert_eq!(for_egui_winit(M::CONTROL | M::ALT), M::ALT);

        let key = |modifiers| egui::Event::Key {
            key: egui::Key::A,
            physical_key: None,
            pressed: true,
            repeat: false,
            modifiers,
        };
        let shown = winit_mods_to_egui(for_egui_winit(M::CONTROL));
        let mut events = vec![
            egui::Event::Text("kept".into()),
            key(shown),
            egui::Event::Text("a".into()),
        ];
        restore_command_mods(&mut events, 1, M::CONTROL);
        assert_eq!(events, vec![egui::Event::Text("kept".into()), key(ctrl)]);

        let mut events = vec![key(shown), egui::Event::Text("a".into())];
        restore_command_mods(&mut events, 0, M::SHIFT);
        assert_eq!(
            events,
            vec![
                key(winit_mods_to_egui(M::SHIFT)),
                egui::Event::Text("a".into())
            ]
        );

        // Super: egui_winit was shown Ctrl; every event gets ⌘ back, and a key typed
        // with Super held types nothing, whatever egui_winit thought was held.
        let shown = winit_mods_to_egui(for_egui_winit(M::SUPER));
        assert!(shown.ctrl && !shown.mac_cmd);
        let wheel = |modifiers| egui::Event::MouseWheel {
            unit: egui::MouseWheelUnit::Line,
            delta: egui::vec2(0.0, 1.0),
            phase: egui::TouchPhase::Move,
            modifiers,
        };
        let mut events = vec![
            egui::Event::ModifiersChanged(shown),
            key(shown),
            wheel(shown),
            egui::Event::Text("v".into()),
        ];
        restore_command_mods(&mut events, 0, M::SUPER);
        assert_eq!(
            events,
            vec![egui::Event::ModifiersChanged(sup), key(sup), wheel(sup)]
        );
    }

    /// While no panel draws, only modifier and focus changes reach egui_winit, so the
    /// queue holds those alone until the next run: the newest of each kind is kept.
    #[test]
    fn idle_state_events_keep_only_the_newest_of_each_kind() {
        use super::keep_latest_state_events;
        let m = |shift| {
            egui::Event::ModifiersChanged(egui::Modifiers {
                shift,
                ..egui::Modifiers::NONE
            })
        };
        let mut events = vec![
            m(true),
            egui::Event::WindowFocused(false),
            m(false),
            egui::Event::WindowFocused(true),
            m(true),
        ];
        keep_latest_state_events(&mut events);
        let blur = egui::Event::WindowFocused(false);
        let focus = egui::Event::WindowFocused(true);
        assert_eq!(events, vec![blur.clone(), focus.clone(), m(true)]);

        // A blur is what makes egui forget held keys, so a focus after it never
        // erases it, and nothing from before it survives it.
        let mut events = vec![m(true), blur.clone(), focus.clone()];
        keep_latest_state_events(&mut events);
        assert_eq!(events, vec![blur.clone(), focus.clone()]);

        let mut events = vec![focus.clone(), m(true), m(false)];
        keep_latest_state_events(&mut events);
        assert_eq!(events, vec![focus, m(false)]);
    }

    use super::*;

    #[test]
    fn headless_debug_hud_lays_out_and_produces_zero_shapes_when_closed() {
        let ctx = egui::Context::default();
        configure_wall_context(&ctx, &glyph_config::settings().wall);

        let terms = [
            HudTerminalInfo {
                id: 1,
                title: "shell-1",
                cols: 80,
                rows: 24,
                scale: 1.0,
                focused: true,
            },
            HudTerminalInfo {
                id: 2,
                title: "",
                cols: 60,
                rows: 18,
                scale: 0.5,
                focused: false,
            },
        ];
        let input = DebugHudInput {
            camera_zoom: 24.5,
            camera_center: Vec2::new(10.0, -5.0),
            viewport: (1600, 1000),
            stats: UploadStats {
                terminals_drawn: 2,
                terminals_uploaded: 1,
                rows_uploaded: 3,
                write_calls: 1,
            },
            terminals: &terms,
        };

        // Closed HUD emits zero shapes and surfaces no repaint request.
        let mut closed = false;
        let out_closed = crate::ui::headless_pass(&ctx, egui::RawInput::default(), |ui| {
            show_debug_hud(ui.ctx(), &mut closed, &input);
        });
        assert!(
            out_closed.shapes.is_empty(),
            "closed HUD must emit zero shapes"
        );
        assert_eq!(
            extract_repaint_after(!out_closed.shapes.is_empty(), &out_closed.viewport_output),
            None,
            "closed HUD must never request a repaint"
        );

        // Open HUD emits shapes, finishes its open animation, settles to idle, and keeps `open == true`.
        let mut open = true;
        let make_raw = |time_secs: f64| egui::RawInput {
            time: Some(time_secs),
            screen_rect: Some(egui::Rect::from_min_size(
                egui::pos2(0.0, 0.0),
                egui::vec2(1600.0, 1000.0),
            )),
            ..Default::default()
        };
        let mut last_out = None;
        for step in 0..4 {
            last_out = Some(crate::ui::headless_pass(
                &ctx,
                make_raw(f64::from(step) * 0.5),
                |ui| {
                    show_debug_hud(ui.ctx(), &mut open, &input);
                },
            ));
        }
        let settled = last_out.expect("ran at least once");
        assert!(open);
        assert!(!settled.shapes.is_empty(), "open HUD must emit UI shapes");
        assert_eq!(
            extract_repaint_after(true, &settled.viewport_output),
            None,
            "settled static HUD must sleep idle without repainting"
        );

        // A panel requesting a timed repaint (e.g. blinking caret) surfaces `Some(delay)`.
        let out_blink = crate::ui::headless_pass(&ctx, make_raw(2.5), |ui| {
            show_debug_hud(ui.ctx(), &mut open, &input);
            ui.ctx().request_repaint_after(Duration::from_millis(250));
        });
        let blink_delay =
            extract_repaint_after(!out_blink.shapes.is_empty(), &out_blink.viewport_output)
                .expect("timed repaint must surface");
        assert!(
            blink_delay <= Duration::from_millis(250),
            "delay={blink_delay:?}"
        );
    }

    #[test]
    fn wall_font_file_exists_and_color_conversion_is_exact() {
        assert!(
            wall_ui_font_path().is_file(),
            "expected monospace UI font at {}",
            wall_ui_font_path().display()
        );
        let c = color32_from_srgb([0.431, 0.906, 0.627, 1.0]);
        assert_eq!(c, egui::Color32::from_rgb(110, 231, 160));
    }

    #[test]
    fn panel_text_is_sans_and_code_stays_mono() {
        let fonts = wall_font_definitions().expect("bundled wall fonts");
        let first = |f: egui::FontFamily| fonts.families[&f][..3].to_vec();
        assert_eq!(
            first(egui::FontFamily::Proportional),
            ["wall_dejavu", "wall_meslo", "wall_mono"]
        );
        assert_eq!(
            first(egui::FontFamily::Monospace),
            ["wall_mono", "wall_meslo", "wall_dejavu"]
        );
        // Titles: DejaVu Sans Bold first, then the sans chain for what it lacks.
        assert_eq!(
            fonts.families[&bold_family()][..2],
            ["wall_dejavu_bold", "wall_dejavu"]
        );
    }

    /// Verifies egui-wgpu renders an opaque dark `egui::Color32` accurately onto
    /// the wall's sRGB target (`Rgba8UnormSrgb`) without double-gamma washout.
    #[test]
    fn gpu_egui_srgb_target_preserves_dark_panel_color() {
        let ctx = glyph_gpu::gpu::test_device::context();
        let format = wgpu::TextureFormat::Rgba8UnormSrgb;
        let mut egui_renderer =
            egui_wgpu::Renderer::new(&ctx.device, format, egui_wgpu::RendererOptions::default());
        let egui_ctx = egui::Context::default();
        configure_wall_context(&egui_ctx, &glyph_config::settings().wall);

        let w = 128u32;
        let h = 128u32;
        let target_col = egui::Color32::from_rgb(0x16, 0x40, 0x2c);
        let raw = egui::RawInput {
            screen_rect: Some(egui::Rect::from_min_size(
                egui::pos2(0.0, 0.0),
                egui::vec2(w as f32, h as f32),
            )),
            ..Default::default()
        };
        let mut full = egui_ctx.run_ui(raw, |ui| {
            let rect =
                egui::Rect::from_min_size(egui::pos2(0.0, 0.0), egui::vec2(w as f32, h as f32));
            ui.ctx()
                .layer_painter(egui::LayerId::background())
                .rect_filled(rect, 0.0, target_col);
        });
        let clipped = egui_ctx.tessellate(full.shapes, full.pixels_per_point);
        assert!(
            !clipped.is_empty(),
            "sRGB probe must emit at least one clipped primitive"
        );
        let screen = egui_wgpu::ScreenDescriptor {
            size_in_pixels: [w, h],
            pixels_per_point: full.pixels_per_point,
        };

        let texture = ctx.device.create_texture(&wgpu::TextureDescriptor {
            label: Some("wall ui srgb test target"),
            size: wgpu::Extent3d {
                width: w,
                height: h,
                depth_or_array_layers: 1,
            },
            mip_level_count: 1,
            sample_count: 1,
            dimension: wgpu::TextureDimension::D2,
            format,
            usage: wgpu::TextureUsages::RENDER_ATTACHMENT | wgpu::TextureUsages::COPY_SRC,
            view_formats: &[],
        });
        let view = texture.create_view(&Default::default());
        let unpadded_bpr = w * 4;
        let padded_bpr = unpadded_bpr.div_ceil(wgpu::COPY_BYTES_PER_ROW_ALIGNMENT)
            * wgpu::COPY_BYTES_PER_ROW_ALIGNMENT;
        let readback = ctx.device.create_buffer(&wgpu::BufferDescriptor {
            label: Some("wall ui srgb readback"),
            size: u64::from(padded_bpr * h),
            usage: wgpu::BufferUsages::COPY_DST | wgpu::BufferUsages::MAP_READ,
            mapped_at_creation: false,
        });

        for (id, deltas) in full.textures_delta.set.drain() {
            for delta in deltas {
                egui_renderer.update_texture(&ctx.device, &ctx.queue, id, &delta);
            }
        }
        let mut encoder = ctx.device.create_command_encoder(&Default::default());
        let user_cmds =
            egui_renderer.update_buffers(&ctx.device, &ctx.queue, &mut encoder, &clipped, &screen);
        if !user_cmds.is_empty() {
            ctx.queue.submit(user_cmds);
        }
        {
            let pass = encoder.begin_render_pass(&wgpu::RenderPassDescriptor {
                label: Some("wall ui srgb test pass"),
                color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                    view: &view,
                    resolve_target: None,
                    ops: wgpu::Operations {
                        load: wgpu::LoadOp::Clear(wgpu::Color::BLACK),
                        store: wgpu::StoreOp::Store,
                    },
                    depth_slice: None,
                })],
                depth_stencil_attachment: None,
                ..Default::default()
            });
            egui_renderer.render(&mut pass.forget_lifetime(), &clipped, &screen);
        }
        encoder.copy_texture_to_buffer(
            wgpu::TexelCopyTextureInfo {
                texture: &texture,
                mip_level: 0,
                origin: wgpu::Origin3d::ZERO,
                aspect: wgpu::TextureAspect::All,
            },
            wgpu::TexelCopyBufferInfo {
                buffer: &readback,
                layout: wgpu::TexelCopyBufferLayout {
                    offset: 0,
                    bytes_per_row: Some(padded_bpr),
                    rows_per_image: Some(h),
                },
            },
            wgpu::Extent3d {
                width: w,
                height: h,
                depth_or_array_layers: 1,
            },
        );
        ctx.queue.submit([encoder.finish()]);
        for id in full.textures_delta.free.drain() {
            egui_renderer.free_texture(&id);
        }

        let slice = readback.slice(..);
        glyph_field::map_read(
            &ctx.device,
            &slice,
            glyph_config::settings().gpu.wait_limit(),
            "wall ui srgb readback",
        );
        let data = slice.get_mapped_range().expect("mapped");
        let idx = ((h / 2) * padded_bpr + (w / 2) * 4) as usize;
        let got = [data[idx], data[idx + 1], data[idx + 2]];
        drop(data);
        readback.unmap();

        assert!(
            got[0].abs_diff(0x16) <= 1 && got[1].abs_diff(0x40) <= 1 && got[2].abs_diff(0x2c) <= 1,
            "expected sRGB #16402c (22, 64, 44) on sRGB target, got {got:?}"
        );
    }

    #[test]
    fn disjoint_ui_rects_are_pairwise_disjoint_cover_all_inputs_and_stay_tight() {
        let w = 3840u32;
        let h = 2344u32;
        // Sidebar on left + topbar across top right + an overlapping corner tooltip.
        let sidebar = PxRect::new(0, 0, 496, 2344).unwrap();
        let topbar = PxRect::new(1980, 20, 3816, 68).unwrap();
        let l_overlap = PxRect::new(400, 0, 900, 60).unwrap();
        let inputs = vec![sidebar, topbar, l_overlap];
        let out = build_disjoint_rects(&inputs, w, h);
        assert!(!out.is_empty());

        // 1) Strictly pairwise disjoint (zero double-blending).
        for i in 0..out.len() {
            for j in (i + 1)..out.len() {
                assert!(
                    !out[i].intersects(out[j]),
                    "output rects must never overlap: {:?} vs {:?}",
                    out[i],
                    out[j]
                );
            }
        }
        // 2) Every sample point inside every input rect is covered by an output rect.
        let covered = |x: u32, y: u32| {
            out.iter()
                .any(|r| x >= r.x0 && x < r.x1 && y >= r.y0 && y < r.y1)
        };
        for r in &inputs {
            for (x, y) in [
                (r.x0, r.y0),
                (r.x1 - 1, r.y0),
                (r.x0, r.y1 - 1),
                (r.x1 - 1, r.y1 - 1),
                ((r.x0 + r.x1) / 2, (r.y0 + r.y1) / 2),
            ] {
                assert!(
                    covered(x, y),
                    "pixel ({x}, {y}) from {r:?} missing in {out:?}"
                );
            }
        }
        // 3) Tightness: total composited area must stay well below 25% of fullscreen.
        let total_area: u64 = out.iter().map(|r| r.area()).sum();
        let full_area = u64::from(w) * u64::from(h);
        assert!(
            total_area * 4 < full_area,
            "expected <25% screen coverage for sidebar+topbar, got {:.1}% ({out:?})",
            (total_area as f64 / full_area as f64) * 100.0
        );
    }

    /// Verifies the offscreen `Rgba8Unorm` `egui` pass + `UiCompositor` renders
    /// exact sRGB panel colors onto an `Rgba8UnormSrgb` target, leaves canvas
    /// pixels outside the panel rect untouched, and reproduces the exact frame
    /// on a reused `composite()` pass without re-running `egui`.
    #[test]
    fn gpu_offscreen_ui_compositor_preserves_srgb_and_reuses_cached_texture() {
        let ctx = glyph_gpu::gpu::test_device::context();
        let target_format = wgpu::TextureFormat::Rgba8UnormSrgb;
        let mut egui_renderer = egui_wgpu::Renderer::new(
            &ctx.device,
            OFFSCREEN_UI_FORMAT,
            egui_wgpu::RendererOptions::default(),
        );
        let mut compositor = UiCompositor::new(&ctx.device, target_format);
        let egui_ctx = egui::Context::default();
        configure_wall_context(&egui_ctx, &glyph_config::settings().wall);

        let w = 128u32;
        let h = 128u32;
        let panel_col = egui::Color32::from_rgb(0x16, 0x40, 0x2c);
        let raw = egui::RawInput {
            screen_rect: Some(egui::Rect::from_min_size(
                egui::pos2(0.0, 0.0),
                egui::vec2(w as f32, h as f32),
            )),
            ..Default::default()
        };
        let mut full = egui_ctx.run_ui(raw, |ui| {
            // Left half only: right half must stay untouched canvas colour.
            let rect = egui::Rect::from_min_size(egui::pos2(0.0, 0.0), egui::vec2(48.0, h as f32));
            ui.ctx()
                .layer_painter(egui::LayerId::background())
                .rect_filled(rect, 0.0, panel_col);
        });
        let clipped = egui_ctx.tessellate(full.shapes, full.pixels_per_point);
        let screen = egui_wgpu::ScreenDescriptor {
            size_in_pixels: [w, h],
            pixels_per_point: full.pixels_per_point,
        };
        let quads = extract_ui_quads(
            &clipped,
            screen.size_in_pixels,
            screen.pixels_per_point,
            1.0,
        );
        assert_eq!(
            quads.len(),
            1,
            "single panel should produce one tight quad: {quads:?}"
        );

        for (id, deltas) in full.textures_delta.set.drain() {
            for delta in deltas {
                egui_renderer.update_texture(&ctx.device, &ctx.queue, id, &delta);
            }
        }

        // 1) Render egui into offscreen `Rgba8Unorm` texture once.
        let mut enc0 = ctx.device.create_command_encoder(&Default::default());
        let user_cmds =
            egui_renderer.update_buffers(&ctx.device, &ctx.queue, &mut enc0, &clipped, &screen);
        if !user_cmds.is_empty() {
            ctx.queue.submit(user_cmds);
        }
        {
            let off_view = compositor.ensure_offscreen(&ctx.device, screen.size_in_pixels);
            let pass = enc0.begin_render_pass(&wgpu::RenderPassDescriptor {
                label: Some("test egui offscreen"),
                color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                    view: off_view,
                    resolve_target: None,
                    ops: wgpu::Operations {
                        load: wgpu::LoadOp::Clear(wgpu::Color::TRANSPARENT),
                        store: wgpu::StoreOp::Store,
                    },
                    depth_slice: None,
                })],
                depth_stencil_attachment: None,
                ..Default::default()
            });
            egui_renderer.render(&mut pass.forget_lifetime(), &clipped, &screen);
        }
        compositor.upload_quads(&ctx.device, &ctx.queue, &quads);
        compositor.mark_populated(true);
        ctx.queue.submit([enc0.finish()]);
        for id in full.textures_delta.free.drain() {
            egui_renderer.free_texture(&id);
        }
        assert!(compositor.has_frame_at((w, h)));

        // 2) Composite the cached offscreen texture onto a fresh sRGB canvas
        //    cleared to a distinct colour (simulating a reused frame with zero egui pass).
        let target = ctx.device.create_texture(&wgpu::TextureDescriptor {
            label: Some("test ui composite target"),
            size: wgpu::Extent3d {
                width: w,
                height: h,
                depth_or_array_layers: 1,
            },
            mip_level_count: 1,
            sample_count: 1,
            dimension: wgpu::TextureDimension::D2,
            format: target_format,
            usage: wgpu::TextureUsages::RENDER_ATTACHMENT | wgpu::TextureUsages::COPY_SRC,
            view_formats: &[],
        });
        let target_view = target.create_view(&Default::default());
        let unpadded_bpr = w * 4;
        let padded_bpr = unpadded_bpr.div_ceil(wgpu::COPY_BYTES_PER_ROW_ALIGNMENT)
            * wgpu::COPY_BYTES_PER_ROW_ALIGNMENT;
        let readback = ctx.device.create_buffer(&wgpu::BufferDescriptor {
            label: Some("test ui composite readback"),
            size: u64::from(padded_bpr * h),
            usage: wgpu::BufferUsages::COPY_DST | wgpu::BufferUsages::MAP_READ,
            mapped_at_creation: false,
        });
        let mut enc1 = ctx.device.create_command_encoder(&Default::default());
        {
            let _clear = enc1.begin_render_pass(&wgpu::RenderPassDescriptor {
                label: Some("test canvas clear"),
                color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                    view: &target_view,
                    resolve_target: None,
                    ops: wgpu::Operations {
                        load: wgpu::LoadOp::Clear(wgpu::Color {
                            r: 0.5,
                            g: 0.1,
                            b: 0.1,
                            a: 1.0,
                        }),
                        store: wgpu::StoreOp::Store,
                    },
                    depth_slice: None,
                })],
                depth_stencil_attachment: None,
                ..Default::default()
            });
        }
        compositor.composite(&mut enc1, &target_view);
        enc1.copy_texture_to_buffer(
            wgpu::TexelCopyTextureInfo {
                texture: &target,
                mip_level: 0,
                origin: wgpu::Origin3d::ZERO,
                aspect: wgpu::TextureAspect::All,
            },
            wgpu::TexelCopyBufferInfo {
                buffer: &readback,
                layout: wgpu::TexelCopyBufferLayout {
                    offset: 0,
                    bytes_per_row: Some(padded_bpr),
                    rows_per_image: Some(h),
                },
            },
            wgpu::Extent3d {
                width: w,
                height: h,
                depth_or_array_layers: 1,
            },
        );
        ctx.queue.submit([enc1.finish()]);

        let slice = readback.slice(..);
        glyph_field::map_read(
            &ctx.device,
            &slice,
            glyph_config::settings().gpu.wait_limit(),
            "test ui composite readback",
        );
        let data = slice.get_mapped_range().expect("mapped");
        let px = |x: u32, y: u32| {
            let i = (y * padded_bpr + x * 4) as usize;
            [data[i], data[i + 1], data[i + 2]]
        };
        let inside = px(20, h / 2);
        let outside = px(100, h / 2);
        drop(data);
        readback.unmap();

        assert!(
            inside[0].abs_diff(0x16) <= 1
                && inside[1].abs_diff(0x40) <= 1
                && inside[2].abs_diff(0x2c) <= 1,
            "panel pixel must decode to exact sRGB #16402c, got {inside:?}"
        );
        assert!(
            outside[0] > 180 && outside[1] < 100,
            "canvas pixel outside panel quad must remain untouched clear colour, got {outside:?}"
        );
    }
}
