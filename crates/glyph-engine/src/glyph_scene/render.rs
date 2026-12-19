//! The wgpu half of a frame (2026-10-26; a renderer of its own since
//! 2026-10-31): `GlyphRenderer::render` asks the scene for the frame on the
//! CPU (`SceneLike::prepare_frame`, `frame.rs`) and `encode_frame` uploads
//! and draws it — the group rows, faces and regions it changed, the
//! field's blocks, the uniforms, the backdrops, then the passes:
//! environment, backdrops, faces and regions, scene meshes, glyphs; the
//! selection mask and tint; the composite. It reads nothing of the scene
//! but the frame, as a host renderer (the makepad port) reads nothing else.

use crate::glyph_scene::cull::Phase;
use crate::glyph_scene::environment::EnvironmentGpu;
use crate::glyph_scene::mesh::MeshPipeline;
use crate::glyph_scene::renderer::{MeshGpu, DEPTH_FORMAT};
use crate::glyph_scene::target::{ViewTarget, POOL_FORMAT};
use crate::glyph_scene::GlyphRenderer;
use crate::scene::{SceneLike, SceneRenderer};
use glyph_field::FieldFrameResources;
use glyph_gpu::gpu::GpuContext;
use glyph_scene_data::{FrameData, GroupRow, MeshInstance, UnitMesh};

impl SceneRenderer for GlyphRenderer {
    fn depth_format(&self) -> wgpu::TextureFormat {
        DEPTH_FORMAT
    }

    fn uses_target_depth(&self) -> bool {
        // Stage L (L3): every glyph pass renders into `ViewTarget`'s own pooled
        // depth texture, never into `FrameTarget::depth_view`.
        false
    }

    fn render(
        &mut self,
        ctx: &GpuContext,
        encoder: &mut wgpu::CommandEncoder,
        target: &crate::scene::FrameTarget<'_>,
        scene: &dyn SceneLike,
        t: f32,
    ) {
        let frame = scene
            .prepare_frame((target.width, target.height), t)
            .expect("a glyph scene prepares every frame");
        self.encode_frame(ctx, encoder, target, &frame);
    }

    fn debug_dump_instances(&self, ctx: &GpuContext, slot: u64, out: &mut [u32]) {
        self.field.read_slot_words(
            &ctx.device,
            &ctx.queue,
            slot as u32,
            out,
            glyph_config::settings().gpu.wait_limit(),
        );
    }
}

impl GlyphRenderer {
    /// Stage L (L3): (re)size the pooled view target to the frame's size
    /// (the first frame, and every resize).
    fn fit_target(&mut self, w: u32, h: u32) {
        let comp = &mut self.composite;
        let stale = comp
            .target
            .as_ref()
            .is_none_or(|t| t.width != w || t.height != h);
        if stale && w > 0 && h > 0 {
            comp.target = Some(ViewTarget::new(
                &self.device,
                w,
                h,
                &comp.scene_cache.composite_bgl,
                &comp.scene_cache.composite_sampler,
            ));
        }
    }

    /// Upload and draw a prepared frame into `target`.
    pub(super) fn encode_frame(
        &mut self,
        ctx: &GpuContext,
        encoder: &mut wgpu::CommandEncoder,
        target: &crate::scene::FrameTarget<'_>,
        frame: &FrameData<'_>,
    ) {
        let crate::scene::FrameTarget {
            color_view,
            color_texture,
            color_format,
            // Stage L (L3): unused — the pass renders into the pool's own
            // depth; the driver's depth is only for direct scenes.
            depth_view: _,
            width,
            height,
        } = *target;
        self.fit_target(width, height);
        if color_format != POOL_FORMAT {
            self.composite.ensure_pipeline(&self.device, color_format);
        }

        // Grow the GPU `group_buf` on demand if verbs allocated past its current capacity.
        let needed_groups = frame.group_rows.len().max(frame.params.max_groups as usize);
        let mut group_buf_grown = false;
        if needed_groups > self.group_buf_cap {
            let new_cap = needed_groups
                .next_power_of_two()
                .max(super::setup::MIN_GROUP_BUF_CAPACITY);
            let new_buf = ctx.device.create_buffer(&wgpu::BufferDescriptor {
                label: Some("group table"),
                size: (new_cap * std::mem::size_of::<GroupRow>()) as u64,
                usage: wgpu::BufferUsages::STORAGE | wgpu::BufferUsages::COPY_DST,
                mapped_at_creation: false,
            });
            ctx.queue
                .write_buffer(&new_buf, 0, bytemuck::cast_slice(&frame.group_rows));
            self.group_buf = new_buf;
            self.group_buf_cap = new_cap;
            group_buf_grown = true;
        }

        // Sync dirty slot sub-ranges, growable item_table, and active group_overrides
        // directly from `frame.field` before encoding passes.
        self.field.sync(&ctx.device, &ctx.queue, frame.field);
        // Sync shared @group(1) atlas (O(1) no-op when clean) and clone the live
        // BindGroup handle so locks are released before pass encoding.
        // Lock ordering invariant: `pipelines` first, then `shared_atlas`.
        let atlas_bg = {
            let pl = self.pipelines.lock().unwrap_or_else(|e| e.into_inner());
            if group_buf_grown {
                self.frame_bg = pl.layouts().create_frame_bind_group(
                    &ctx.device,
                    "glyph scene frame bg (g0)",
                    &FieldFrameResources {
                        camera: &self.camera_buf,
                        params: &self.params_buf,
                        groups: &self.group_buf,
                        clip_boxes: &self.clip_boxes_buf,
                    },
                );
            }
            let mut atlas = self.shared_atlas.lock().unwrap_or_else(|e| e.into_inner());
            let _ = atlas.sync(&ctx.device, &ctx.queue, pl.layouts());
            atlas.bind_group().clone()
        };

        // The tables first: the group rows the resolve changed go up before any
        // pass reads a row (the glyph pass); when `group_buf` just reallocated,
        // every live row was uploaded above.
        if !group_buf_grown {
            super::nodes::write_runs(
                &ctx.queue,
                &self.group_buf,
                bytemuck::cast_slice(&frame.group_rows),
                std::mem::size_of::<GroupRow>(),
                &frame.group_runs,
            );
        }
        if let (Some(faces), Some(buf)) = (&frame.faces, &self.face_instances) {
            super::nodes::write_runs(
                &ctx.queue,
                buf,
                bytemuck::cast_slice(faces),
                std::mem::size_of::<MeshInstance>(),
                &frame.face_runs,
            );
        }
        if let (Some(regions), Some(gpu)) = (&frame.regions, &self.regions) {
            gpu.upload(&ctx.queue, regions, frame.picked_region, &frame.region_runs);
        }
        if ctx.profiler.is_some() {
            let c = &frame.costs;
            if !frame.group_runs.is_empty() {
                glyph_gpu::gpu::record_cpu_scope(ctx, "group nodes flush (CPU)", c.rows.ms);
            }
            if c.faces.rows > 0 {
                glyph_gpu::gpu::record_cpu_scope(ctx, "library faces (CPU)", c.faces.ms);
            }
            if c.regions.composed > 0 {
                glyph_gpu::gpu::record_cpu_scope(ctx, "library regions (CPU)", c.regions.ms);
            }
            if self.backdrops.is_some() {
                glyph_gpu::gpu::record_cpu_scope(ctx, "cull (CPU)", f64::from(c.cull_ms));
            }
            if c.library != (0.0, 0.0) {
                glyph_gpu::gpu::record_cpu_scope(ctx, "library ease (CPU)", c.library.0);
                glyph_gpu::gpu::record_cpu_scope(ctx, "library move notes (CPU)", c.library.1);
            }
        }
        // GLYPH_LIBRARY_TIMING: one line per frame the regions did anything (a
        // settled library prints nothing): refits taken, instances composed,
        // instances and bytes uploaded, and the CPU time of it all.
        let rc = &frame.costs.regions;
        if (rc.refits > 0 || rc.composed > 0) && std::env::var_os("GLYPH_LIBRARY_TIMING").is_some()
        {
            println!(
                "REGIONTIME refits={} composed={} uploaded={} upload_bytes={} prepare_ms={:.4}",
                rc.refits, rc.composed, rc.uploaded, rc.bytes, rc.ms
            );
        }

        ctx.queue
            .write_buffer(&self.camera_buf, 0, bytemuck::bytes_of(&frame.uniform));
        if group_buf_grown || self.params_uploaded.get() != frame.params_generation {
            let mut gpu_params = frame.params;
            gpu_params.max_groups = self.group_buf_cap as u32;
            ctx.queue
                .write_buffer(&self.params_buf, 0, bytemuck::bytes_of(&gpu_params));
            self.params_uploaded.set(frame.params_generation);
        }
        // Lazily initialize EnvironmentGpu only when the environment pass is actually enabled.
        if let Some(env) = &frame.env {
            let env_gpu = self.environment.get_or_insert_with(|| {
                EnvironmentGpu::new_cached(&self.device, DEPTH_FORMAT, &self.scene_cache)
            });
            env_gpu.write(&ctx.queue, env);
        }
        // The CPU cull's backdrop survivors, dirty-gated so stationary frames upload 0 B.
        if let Some(bd) = &self.backdrops {
            bd.upload(&ctx.queue, &frame.backdrops);
        }

        let has_meshes = !frame.quads.is_empty() || !frame.cubes.is_empty();
        let has_faces = frame.faces.is_some() && self.face_instances.is_some();
        if has_meshes || has_faces {
            let mg = self.mesh_gpu.get_or_insert_with(|| {
                let shared = self.scene_cache.mesh_shared(&ctx.device, POOL_FORMAT);
                let frame_bg = ctx.device.create_bind_group(&wgpu::BindGroupDescriptor {
                    label: Some("mesh frame bg"),
                    layout: &shared.frame_bgl,
                    entries: &[wgpu::BindGroupEntry {
                        binding: 0,
                        resource: self.camera_buf.as_entire_binding(),
                    }],
                });
                let pipeline = MeshPipeline::new_with_shared(&ctx.device, shared);
                MeshGpu { pipeline, frame_bg }
            });
            if has_meshes {
                mg.pipeline.prepare(
                    &ctx.device,
                    &ctx.queue,
                    frame.meshes_generation,
                    frame.quads,
                    frame.cubes,
                );
            }
        }

        // Stage L (L4): lazily build `SelectionFx` (`PipeMode::Mask` + `fs_tint`)
        // and allocate `ViewTarget`'s ping-pong color target + mask texture only on
        // frames carrying an active selection.
        if frame.selection.is_some() {
            self.composite.ensure_selection_fx(
                &self.device,
                &self.pipelines,
                ctx.profile.glyph_footprint(),
            );
            let comp = &mut self.composite;
            let fx = comp
                .selection_fx
                .as_ref()
                .expect("selection_fx just initialized");
            if let Some(vt) = comp.target.as_mut() {
                let _ = vt.ensure_selection(
                    &self.device,
                    &comp.scene_cache.composite_bgl,
                    &comp.scene_cache.composite_sampler,
                    fx,
                );
            }
        }

        // Stage L (L3): the phase lists draw into the pooled view target's
        // primary slot (`color_a`) and composite into the driver's view at the
        // end of render (or through `color_b` when a selection is tinted).
        let scene = &*self;
        let comp = &scene.composite;
        let vt = comp
            .target
            .as_ref()
            .expect("L3: set_viewport must run before render (both drivers call it)");
        assert_eq!(
            (vt.width, vt.height),
            (width, height),
            "L3: pool/viewport size mismatch (set_viewport out of sync with the driver)"
        );

        // Stage H: pass-level GPU timer (TIMESTAMP_QUERY; pass-boundary writes,
        // so it works on Metal). Nested in-pass scopes below additionally need
        // TIMESTAMP_QUERY_INSIDE_PASSES — where unsupported they simply report
        // no time. Queries must always be closed, timing or not.
        let pass_query = ctx
            .profiler
            .as_ref()
            .map(|p| p.borrow().begin_pass_query("glyph field pass", encoder));
        // Stage L (L3): the pass renders into the pooled target.
        let draw_depth_view = &vt.depth;
        let draw_color_view = &vt.color_view_a;

        let mut pass = encoder.begin_render_pass(&wgpu::RenderPassDescriptor {
            label: Some("glyph field pass"),
            timestamp_writes: pass_query
                .as_ref()
                .and_then(|q| q.render_pass_timestamp_writes()),
            color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                view: draw_color_view,
                resolve_target: None,
                ops: wgpu::Operations {
                    load: wgpu::LoadOp::Clear(glyph_config::wgpu_color(frame.clear_color)),
                    store: wgpu::StoreOp::Store,
                },
                depth_slice: None,
            })],
            depth_stencil_attachment: Some(wgpu::RenderPassDepthStencilAttachment {
                view: draw_depth_view,
                depth_ops: Some(wgpu::Operations {
                    load: wgpu::LoadOp::Clear(0.0),
                    store: wgpu::StoreOp::Store,
                }),
                stencil_ops: None,
            }),
            ..Default::default()
        });
        // The environment (ground/sky) goes down first, opaque, writing depth;
        // everything after sorts against it. Off: nothing recorded.
        if frame.env.is_some() {
            if let Some(env_gpu) = &scene.environment {
                env_gpu.draw(&mut pass);
            }
        }
        // Stage L (L2): record the phase lists in phase order — Backdrop
        // first, Glyphs second, exactly the Stage F order. Empty phases
        // record nothing (the legacy --no-cull branch has no Backdrop
        // content; an all-near-LOD frame has none either). Profiler query
        // names unchanged ("backdrop stream", "glyph stream").
        for phase in [Phase::Backdrop, Phase::Glyphs] {
            match phase {
                Phase::Selection => unreachable!(
                    "L4: the Selection phase renders into its own mask target, \
                 never inside the glyph field pass"
                ),
                Phase::Backdrop => {
                    // Far LOD stream first: one instanced draw over the
                    // compacted backdrop quads (plain draw — no indirect
                    // machinery, see the module header). The pipeline lives
                    // in CullState; the legacy branch never reaches in here
                    // (its backdrops list is empty).
                    if let Some(bd) = &scene.backdrops {
                        if !frame.backdrops.is_empty() {
                            let q = ctx
                                .profiler
                                .as_ref()
                                .map(|p| p.borrow().begin_query("backdrop stream", &mut pass));
                            pass.set_pipeline(&bd.pipeline);
                            pass.set_bind_group(0, &bd.bind_group, &[]);
                            pass.draw(0..6, 0..frame.backdrops.len() as u32);
                            if let (Some(p), Some(q)) = (&ctx.profiler, q) {
                                p.borrow().end_query(&mut pass, q);
                            }
                        }
                    }

                    // The library's faces take the scene meshes' place (a
                    // library load has no other scene mesh): same pipeline,
                    // same position in the phase.
                    if let (Some(faces), Some(buf), Some(mg)) =
                        (&frame.faces, &scene.face_instances, &scene.mesh_gpu)
                    {
                        mg.pipeline.render_from(
                            &mut pass,
                            UnitMesh::Quad,
                            0..faces.len() as u32,
                            &mg.frame_bg,
                            buf,
                        );
                    }
                    // The regions after the faces (a page hides the walls
                    // behind it), before the glyphs (which read over them).
                    if let Some(regions) = &scene.regions {
                        regions.draw(&mut pass);
                    }
                    if has_meshes {
                        if let Some(mg) = &scene.mesh_gpu {
                            let q_len = frame.quads.len() as u32;
                            let c_len = frame.cubes.len() as u32;
                            if q_len > 0 {
                                mg.pipeline.render(
                                    &mut pass,
                                    UnitMesh::Quad,
                                    0..q_len,
                                    &mg.frame_bg,
                                );
                            }
                            if c_len > 0 {
                                mg.pipeline.render(
                                    &mut pass,
                                    UnitMesh::Cube,
                                    q_len..(q_len + c_len),
                                    &mg.frame_bg,
                                );
                            }
                        }
                    }
                }
                Phase::Glyphs => {
                    // Glyph stream: zero-allocation slice borrow from `ChunkRanges::pairs()`,
                    // binding unified @group(0) frame, @group(1) SharedGlyphAtlas, and
                    // @group(2) per-chunk buffers inside `record_draws`.
                    let q = ctx
                        .profiler
                        .as_ref()
                        .map(|p| p.borrow().begin_query("glyph stream", &mut pass));
                    pass.set_pipeline(&scene.normal_pipeline);
                    pass.set_bind_group(glyph_field::GROUP_FRAME, &scene.frame_bg, &[]);
                    pass.set_bind_group(glyph_field::GROUP_ATLAS, &atlas_bg, &[]);
                    scene
                        .field
                        .record_draws(&mut pass, frame.glyph_ranges.pairs());
                    if let (Some(p), Some(q)) = (&ctx.profiler, q) {
                        p.borrow().end_query(&mut pass, q);
                    }
                }
            }
        }
        drop(pass);
        if let (Some(p), Some(q)) = (&ctx.profiler, pass_query) {
            p.borrow().end_query(encoder, q);
        }

        // Stage L (L4): the Selection phase — own mask target ⇒ own pass,
        // rendered after Glyphs. When no selection exists, neither `SelectionFx`
        // nor the ping-pong/mask textures are allocated and the L3 command
        // stream is unchanged (every golden frame).
        let selection_phase = frame.selection.is_some().then_some(Phase::Selection);
        let mut composite_src: (&wgpu::Texture, &wgpu::BindGroup) = (&vt.color_a, &vt.bind_group_a);
        if let (Some(Phase::Selection), Some(fx), Some(sel_targets)) =
            (selection_phase, &comp.selection_fx, &vt.selection)
        {
            let sel = frame
                .selection
                .as_ref()
                .expect("selection_phase implies selection");
            // Mask pass: the selected glyph quads into the mask target
            // (glyph coverage in alpha). Blend disabled; no depth.
            let mask_query = ctx
                .profiler
                .as_ref()
                .map(|p| p.borrow().begin_pass_query("selection mask pass", encoder));
            {
                let mut pass = encoder.begin_render_pass(&wgpu::RenderPassDescriptor {
                    label: Some("selection mask pass"),
                    timestamp_writes: mask_query
                        .as_ref()
                        .and_then(|q| q.render_pass_timestamp_writes()),
                    color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                        view: &sel_targets.mask_view,
                        resolve_target: None,
                        ops: wgpu::Operations {
                            // TRANSPARENT, not BLACK: wgpu::Color::BLACK is
                            // (0,0,0,1) — clearing to alpha=1 blanketed the
                            // whole mask (uniform tint over the frame; caught
                            // by the K6 eyeball + a mask-dump probe).
                            load: wgpu::LoadOp::Clear(wgpu::Color::TRANSPARENT),
                            store: wgpu::StoreOp::Store,
                        },
                        depth_slice: None,
                    })],
                    depth_stencil_attachment: None,
                    ..Default::default()
                });
                pass.set_pipeline(&fx.mask_pipeline);
                pass.set_bind_group(glyph_field::GROUP_FRAME, &scene.frame_bg, &[]);
                pass.set_bind_group(glyph_field::GROUP_ATLAS, &atlas_bg, &[]);
                scene.field.record_draws(&mut pass, sel.ranges.pairs());
            }
            if let (Some(p), Some(q)) = (&ctx.profiler, mask_query) {
                p.borrow().end_query(encoder, q);
            }
            // Tint pass: color_a + mask → color_b (additive coverage-weighted tint);
            // the composite reads color_b below.
            composite_src = (&sel_targets.color_b, &sel_targets.bind_group_b);
            let tint_query = ctx
                .profiler
                .as_ref()
                .map(|p| p.borrow().begin_pass_query("selection tint pass", encoder));
            {
                let mut pass = encoder.begin_render_pass(&wgpu::RenderPassDescriptor {
                    label: Some("selection tint pass"),
                    timestamp_writes: tint_query
                        .as_ref()
                        .and_then(|q| q.render_pass_timestamp_writes()),
                    color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                        view: &sel_targets.color_view_b,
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
                pass.set_pipeline(&fx.tint_pipeline);
                pass.set_bind_group(0, &sel_targets.tint_bg, &[]);
                pass.draw(0..3, 0..1);
            }
            if let (Some(p), Some(q)) = (&ctx.profiler, tint_query) {
                p.borrow().end_query(encoder, q);
            }
        }

        // Stage L (L3): composite the pooled target into the driver's view.
        if color_format == POOL_FORMAT {
            // Offscreen/oracle path: same format, 1:1, no scaling —
            // copy_texture_to_texture is bit-exact BY CONSTRUCTION (this
            // is the gate-critical path; it cannot fail a byte compare).
            assert_eq!(
                color_format, POOL_FORMAT,
                "L3: copy composite requires matching formats (deliberately loud)"
            );
            encoder.copy_texture_to_texture(
                wgpu::TexelCopyTextureInfo {
                    texture: composite_src.0,
                    mip_level: 0,
                    origin: wgpu::Origin3d::ZERO,
                    aspect: wgpu::TextureAspect::All,
                },
                wgpu::TexelCopyTextureInfo {
                    texture: color_texture,
                    mip_level: 0,
                    origin: wgpu::Origin3d::ZERO,
                    aspect: wgpu::TextureAspect::All,
                },
                wgpu::Extent3d {
                    width,
                    height,
                    depth_or_array_layers: 1,
                },
            );
        } else {
            // Windowed path: the surface (Bgra8UnormSrgb) is
            // component-order-incompatible with the pool, so a copy is
            // invalid — fullscreen shader composite instead. The pass
            // clears-then-overwrites every pixel (blend disabled).
            let composite_query = ctx
                .profiler
                .as_ref()
                .map(|p| p.borrow().begin_pass_query("composite pass", encoder));
            {
                let mut pass = encoder.begin_render_pass(&wgpu::RenderPassDescriptor {
                    label: Some("composite pass"),
                    timestamp_writes: composite_query
                        .as_ref()
                        .and_then(|q| q.render_pass_timestamp_writes()),
                    color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                        view: color_view,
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
                let comp_pipeline = comp
                    .pipelines
                    .get(&color_format)
                    .expect("composite pipeline cached for color_format above");
                pass.set_pipeline(comp_pipeline);
                pass.set_bind_group(0, composite_src.1, &[]);
                pass.draw(0..3, 0..1);
            }
            if let (Some(p), Some(q)) = (&ctx.profiler, composite_query) {
                p.borrow().end_query(encoder, q);
            }
        }
    }
}
