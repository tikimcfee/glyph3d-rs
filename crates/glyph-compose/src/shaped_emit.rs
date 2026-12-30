//! Converts [`glyph_shaper::ShapedLine`] output and a [`glyph_font::FontAtlas`] into 20 B
//! [`glyph_field_derived::DerivedSlot`] instances and [`glyph_field::ItemParamsGpu::shaped_text`]
//! rows for `glyph_field_derived.wgsl`.
//!
//! - `ShapedGlyphKind::Outline` glyphs encode lazily into additive `GLYPH_MODE_INK` (`mode = 4`)
//!   atlas slots via [`FontAtlas::resolve_shaped_glyph`].
//! - `ShapedGlyphKind::Emoji` clusters batch-predecode via [`FontAtlas::predecode_emoji_keys`]
//!   and emit inline `GLYPH_MODE_BITMAP` (`mode = 1`) slots via [`FontAtlas::resolve_emoji_cluster`].
//! - Per-glyph `vertical_offset_em` is carried in each slot's upper 14-bit `fp14` lane
//!   (`DerivedSlot::shaped`), supporting both 2048-upem Arabic joins and unclamped 30+ mark
//!   Zalgo towers.

use glyph_field::ItemParamsGpu;
use glyph_field_derived::DerivedSlot;
use glyph_font::{FontAtlas, BLANK_SLOT};
use glyph_shaper::{ShapedGlyph, ShapedGlyphKind, ShapedLine};

/// Geometric specification for one [`ItemParamsGpu::shaped_text`] row in item-local units
/// (`+Y` pointing up).
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct ShapedLineItemSpec {
    /// Group table index (`GroupRow`) owning this shaped text block.
    pub group_index: u32,
    /// Horizontal origin added unconditionally to every emitted slot's `x` position.
    pub origin_x: f32,
    /// Top-edge Y of row `0` (`row_y = origin_y - row * line_height`).
    pub origin_y: f32,
    /// Constant depth Z of this shaped text block.
    pub origin_z: f32,
    /// Pixel/world size of `1.0` OpenType em (`units_per_em`).
    pub em_size: f32,
    /// Vertical distance between consecutive rows (`row 0`, `row 1`, ...).
    pub line_height: f32,
    /// Downward distance from `row_y` to the typographic baseline (`baseline_y = row_y - baseline_offset`).
    pub baseline_offset: f32,
}

impl ShapedLineItemSpec {
    /// Build the corresponding [`ItemParamsGpu::shaped_text`] row (`ITEM_FLAG_SHAPED`).
    #[inline]
    #[must_use]
    pub fn to_item_params_gpu(self) -> ItemParamsGpu {
        ItemParamsGpu::shaped_text(
            self.group_index,
            self.origin_x,
            self.origin_y,
            self.origin_z,
            self.em_size,
            self.line_height,
            self.baseline_offset,
        )
    }

    /// Compute a standard top-anchored baseline offset (`ascender_em * em_size`, plus half any
    /// extra vertical leading when `line_height > natural_height`) from a [`ShapedLine`]'s
    /// primary font metrics.
    #[inline]
    #[must_use]
    pub fn baseline_offset_for_line(
        shaped_line: &ShapedLine,
        em_size: f32,
        line_height: f32,
    ) -> f32 {
        let natural_height = (shaped_line.ascender_em - shaped_line.descender_em) * em_size;
        let extra_leading = (line_height - natural_height).max(0.0);
        shaped_line.ascender_em * em_size + extra_leading * 0.5
    }
}

/// Pack normalized sRGB `[r, g, b, a]` channels in `0.0..=1.0` into the `u32` RGBA8 format
/// expected by [`DerivedSlot::color`] (`R | (G << 8) | (B << 16) | (A << 24)`).
#[inline]
#[must_use]
pub fn pack_srgb_rgba8(color_srgb: [f32; 4]) -> u32 {
    let channel = |value: f32| -> u32 { (value.clamp(0.0, 1.0) * 255.0).round() as u32 };
    channel(color_srgb[0])
        | (channel(color_srgb[1]) << 8)
        | (channel(color_srgb[2]) << 16)
        | (channel(color_srgb[3]) << 24)
}

/// Emit 20 B [`DerivedSlot::shaped`] instances for every visible outline and color-emoji glyph
/// in `shaped_line`, using a uniform `color_rgba8`.
///
/// Returns the number of slots appended to `out_slots`.
#[expect(
    clippy::too_many_arguments,
    reason = "shaped GPU slot emission requires atlas, shaped line, geometry, color, item index, and output buffer"
)]
pub fn emit_shaped_line_slots(
    atlas: &mut FontAtlas,
    shaped_line: &ShapedLine,
    em_size: f32,
    row: u32,
    x_offset: f32,
    color_rgba8: u32,
    item_index: u32,
    out_slots: &mut Vec<DerivedSlot>,
) -> usize {
    emit_shaped_line_slots_colored(
        atlas,
        shaped_line,
        em_size,
        row,
        x_offset,
        item_index,
        out_slots,
        |_| color_rgba8,
    )
}

/// Emit 20 B [`DerivedSlot::shaped`] instances for every visible outline and color-emoji glyph
/// in `shaped_line`, allowing per-glyph syntax/span coloring via `color_for_glyph`.
///
/// Shaped items (`ITEM_FLAG_SHAPED`) interpret `ItemParamsGpu::glyph_y_off` as the baseline
/// offset (not a top-anchored cell inset) and apply `fp14` `vertical_offset_em` exclusively on
/// `GLYPH_MODE_INK` and `GLYPH_MODE_BITMAP` slots. Every emitted slot here resolves strictly to
/// `GLYPH_MODE_INK` (outlines) or `GLYPH_MODE_BITMAP` (color emoji) — never cell-normalized
/// `GLYPH_MODE_OUTLINE` or `GLYPH_MODE_SPRITE`.
///
/// Because `shaped_line.glyphs` is emitted in strictly monotonic logical `cluster_byte_start`
/// order even for RTL and bidirectional text, `color_for_glyph` can walk logical byte-range
/// color spans in linear time without backtracking.
///
/// Returns the number of slots appended to `out_slots`.
#[expect(
    clippy::too_many_arguments,
    reason = "shaped GPU slot emission with per-glyph coloring requires atlas, shaped line, geometry, item index, output buffer, and color callback"
)]
pub fn emit_shaped_line_slots_colored(
    atlas: &mut FontAtlas,
    shaped_line: &ShapedLine,
    em_size: f32,
    row: u32,
    x_offset: f32,
    item_index: u32,
    out_slots: &mut Vec<DerivedSlot>,
    mut color_for_glyph: impl FnMut(&ShapedGlyph) -> u32,
) -> usize {
    if shaped_line.glyphs.is_empty() || !em_size.is_finite() || em_size <= 0.0 {
        return 0;
    }

    // Batch-hint unseen color-emoji keys before serial slot resolution so `SparseEmojiSource`
    // can decode PNGs in parallel.
    let emoji_keys: Vec<&str> = shaped_line
        .glyphs
        .iter()
        .filter_map(|glyph| match &glyph.kind {
            ShapedGlyphKind::Emoji { cluster_text } => Some(cluster_text.as_str()),
            ShapedGlyphKind::Outline { .. } => None,
        })
        .collect();
    if !emoji_keys.is_empty() {
        atlas.predecode_emoji_keys(&emoji_keys);
    }

    let initial_len = out_slots.len();
    out_slots.reserve(shaped_line.glyphs.len());

    for glyph in &shaped_line.glyphs {
        let slot_id = match &glyph.kind {
            ShapedGlyphKind::Outline {
                font_index,
                glyph_id,
            } => atlas.resolve_shaped_glyph(*font_index, *glyph_id),
            ShapedGlyphKind::Emoji { cluster_text } => atlas
                .resolve_emoji_cluster(cluster_text)
                .unwrap_or(BLANK_SLOT),
        };
        if slot_id == BLANK_SLOT {
            continue;
        }
        debug_assert!(
            atlas.is_ink_slot(slot_id) || atlas.is_bitmap_slot(slot_id),
            "ITEM_FLAG_SHAPED slots must be GLYPH_MODE_INK or GLYPH_MODE_BITMAP (slot={slot_id})"
        );
        let color_rgba8 = color_for_glyph(glyph);
        let pen_x = x_offset + glyph.x_position_em * em_size;
        out_slots.push(DerivedSlot::shaped(
            pen_x,
            row,
            slot_id,
            glyph.vertical_offset_em,
            color_rgba8,
            item_index,
        ));
    }

    out_slots.len() - initial_len
}

#[cfg(test)]
mod tests {
    use std::path::Path;

    use glyph_field::ItemLayout;
    use glyph_field_derived::SlotPayload;
    use glyph_font::{FontChainBuilder, GLYPH_MODE_BITMAP, GLYPH_MODE_INK, NOTO_SANS_FAMILY};
    use glyph_shaper::{ShapingFamilyKey, ShapingOptions, TextShaper};

    use super::*;

    #[test]
    fn emit_shaped_line_slots_emits_mode_ink_outlines_bitmap_emoji_and_zalgo_fp14() {
        let fonts_dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../assets/fonts");
        let (atlas, _primary_family) = FontChainBuilder::new()
            .fonts_dir(&fonts_dir)
            .include_ui_sans(true)
            .build()
            .expect("build atlas");
        let mut atlas = atlas.with_emoji_source(|cluster: &str| (cluster == "🔥").then_some(7u32));

        let noto_family = atlas.family_id(NOTO_SANS_FAMILY).expect("noto-sans");
        let mut shaper = TextShaper::new();
        let family_key = ShapingFamilyKey::regular(noto_family.0 as u32);

        let line_text = format!("Hi 🔥 q{}", "\u{0301}".repeat(25));
        let shaped = shaper.shape_line(&atlas, family_key, &line_text, &ShapingOptions::new());

        let em_size = 20.0;
        let line_height = 28.0;
        let baseline_offset =
            ShapedLineItemSpec::baseline_offset_for_line(&shaped, em_size, line_height);
        let item = ShapedLineItemSpec {
            group_index: 0,
            origin_x: 16.0,
            origin_y: -24.0,
            origin_z: 0.0,
            em_size,
            line_height,
            baseline_offset,
        }
        .to_item_params_gpu();
        assert_eq!(item.layout(), ItemLayout::Shaped);

        let white = pack_srgb_rgba8([1.0, 1.0, 1.0, 1.0]);
        let mut slots = Vec::new();
        let emitted =
            emit_shaped_line_slots(&mut atlas, &shaped, em_size, 0, 0.0, white, 0, &mut slots);
        assert!(
            emitted >= 29,
            "expected outline + emoji + 25 Zalgo marks, got {emitted}"
        );

        let mut saw_ink = false;
        let mut saw_bitmap = false;
        let mut max_vertical_offset_em = 0.0_f32;
        for slot in &slots {
            let map_entry = atlas.map_entry(slot.glyph_id());
            if map_entry[2] == GLYPH_MODE_INK {
                saw_ink = true;
            } else if map_entry[2] == GLYPH_MODE_BITMAP {
                saw_bitmap = true;
            }
            match slot.unpack_payload(&item) {
                SlotPayload::Shaped { vertical_offset_em } => {
                    max_vertical_offset_em = max_vertical_offset_em.max(vertical_offset_em);
                }
                SlotPayload::Grid { .. } => panic!("shaped item must unpack SlotPayload::Shaped"),
            }
        }
        assert!(saw_ink, "expected GLYPH_MODE_INK slots for shaped outlines");
        assert!(
            saw_bitmap,
            "expected GLYPH_MODE_BITMAP slot for inline emoji"
        );
        assert!(
            max_vertical_offset_em > 2.5,
            "expected towering unclamped fp14 vertical_offset_em (> 2.5 em), got {max_vertical_offset_em}"
        );
    }
}

#[cfg(all(test, feature = "wgpu"))]
mod shaped_gpu_tests {
    use std::path::Path;
    use std::time::Duration;

    use glam::{Mat4, Vec3};
    use glyph_field::{
        FieldFrameResources, FieldParams, FieldTargets, Footprint, GlyphFieldGpu, GroupRow,
        PipeMode, GROUP_ATLAS, GROUP_FRAME,
    };
    use glyph_field_derived::{DerivedField, DerivedFieldGpu, DerivedPipelines};
    use glyph_font::{FontChainBuilder, NOTO_SANS_FAMILY};
    use glyph_gpu::readback_rgba8;
    use glyph_shaper::{ShapedGlyphKind, ShapingFamilyKey, ShapingOptions, TextShaper};
    use glyph_text::SharedGlyphAtlas;
    use wgpu::util::DeviceExt;

    use crate::batch::{hud_view_proj_y_up, FieldCameraUniform};
    use crate::{emit_shaped_line_slots, pack_srgb_rgba8, ShapedLineItemSpec};

    const TARGET_WIDTH: u32 = 512;
    const TARGET_HEIGHT: u32 = 256;
    const GPU_READBACK_TIMEOUT: Duration = Duration::from_secs(15);

    fn render_shaped_scene(
        gpu_context: &glyph_gpu::gpu::GpuContext,
        pipelines: &mut DerivedPipelines,
        shared_atlas: &SharedGlyphAtlas,
        field_gpu: &DerivedFieldGpu,
        slot_count: usize,
        footprint: Footprint,
    ) -> Vec<u8> {
        let device = &gpu_context.device;
        let queue = &gpu_context.queue;
        let format = wgpu::TextureFormat::Rgba8UnormSrgb;

        let color_texture = device.create_texture(&wgpu::TextureDescriptor {
            label: Some("shaped_gpu_test_color"),
            size: wgpu::Extent3d {
                width: TARGET_WIDTH,
                height: TARGET_HEIGHT,
                depth_or_array_layers: 1,
            },
            mip_level_count: 1,
            sample_count: 1,
            dimension: wgpu::TextureDimension::D2,
            format,
            usage: wgpu::TextureUsages::RENDER_ATTACHMENT | wgpu::TextureUsages::COPY_SRC,
            view_formats: &[],
        });
        let color_view = color_texture.create_view(&wgpu::TextureViewDescriptor::default());

        let view_proj = hud_view_proj_y_up((TARGET_WIDTH as f32, TARGET_HEIGHT as f32));
        let camera_uniform = FieldCameraUniform::new(
            view_proj,
            Vec3::new(0.0, 0.0, 1000.0),
            (TARGET_WIDTH as f32, TARGET_HEIGHT as f32),
            1.0,
        );
        let camera_buffer = device.create_buffer_init(&wgpu::util::BufferInitDescriptor {
            label: Some("shaped_gpu_test_camera"),
            contents: bytemuck::bytes_of(&camera_uniform),
            usage: wgpu::BufferUsages::UNIFORM,
        });
        let stage_params = FieldParams::stage(1, true, 1.0, 1.0);
        let params_buffer = device.create_buffer_init(&wgpu::util::BufferInitDescriptor {
            label: Some("shaped_gpu_test_params"),
            contents: bytemuck::bytes_of(&stage_params),
            usage: wgpu::BufferUsages::UNIFORM,
        });
        let group_row = GroupRow::identity([0.0, 0.0, 0.0]);
        let groups_buffer = device.create_buffer_init(&wgpu::util::BufferInitDescriptor {
            label: Some("shaped_gpu_test_groups"),
            contents: bytemuck::bytes_of(&group_row),
            usage: wgpu::BufferUsages::STORAGE,
        });
        let identity_clip = Mat4::IDENTITY.to_cols_array();
        let clip_boxes_buffer = device.create_buffer_init(&wgpu::util::BufferInitDescriptor {
            label: Some("shaped_gpu_test_clip_boxes"),
            contents: bytemuck::cast_slice(&identity_clip),
            usage: wgpu::BufferUsages::STORAGE,
        });
        let frame_bind_group = pipelines.layouts().create_frame_bind_group(
            device,
            "shaped_gpu_test_frame_bg",
            &FieldFrameResources {
                camera: &camera_buffer,
                params: &params_buffer,
                groups: &groups_buffer,
                clip_boxes: &clip_boxes_buffer,
            },
        );

        let targets = FieldTargets::flat(format, 1, footprint, PipeMode::Normal);
        let pipeline = pipelines.pipeline(device, targets, None);

        let mut encoder = device.create_command_encoder(&wgpu::CommandEncoderDescriptor {
            label: Some("shaped_gpu_test_encoder"),
        });
        {
            let mut render_pass = encoder.begin_render_pass(&wgpu::RenderPassDescriptor {
                label: Some("shaped_gpu_test_pass"),
                color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                    view: &color_view,
                    resolve_target: None,
                    depth_slice: None,
                    ops: wgpu::Operations {
                        load: wgpu::LoadOp::Clear(wgpu::Color::BLACK),
                        store: wgpu::StoreOp::Store,
                    },
                })],
                depth_stencil_attachment: None,
                occlusion_query_set: None,
                timestamp_writes: None,
                multiview_mask: None,
            });
            render_pass.set_pipeline(pipeline);
            render_pass.set_bind_group(GROUP_FRAME, &frame_bind_group, &[]);
            render_pass.set_bind_group(GROUP_ATLAS, shared_atlas.bind_group(), &[]);
            field_gpu.record_draws(&mut render_pass, &[(0, 0..slot_count as u32)]);
        }
        queue.submit(Some(encoder.finish()));

        readback_rgba8(gpu_context, &color_texture, false, GPU_READBACK_TIMEOUT)
            .expect("readback shaped MODE_INK GPU test pixels")
    }

    fn lit_pixel_bounds_in_column(
        rgba: &[u8],
        x_start: u32,
        x_end: u32,
    ) -> Option<(u32, u32, u32, u32)> {
        let mut min_x = u32::MAX;
        let mut max_x = 0u32;
        let mut min_y = u32::MAX;
        let mut max_y = 0u32;
        for pixel_y in 0..TARGET_HEIGHT {
            for pixel_x in x_start..x_end.min(TARGET_WIDTH) {
                let offset = ((pixel_y * TARGET_WIDTH + pixel_x) * 4) as usize;
                if rgba[offset] > 24 || rgba[offset + 1] > 24 || rgba[offset + 2] > 24 {
                    min_x = min_x.min(pixel_x);
                    max_x = max_x.max(pixel_x);
                    min_y = min_y.min(pixel_y);
                    max_y = max_y.max(pixel_y);
                }
            }
        }
        (min_x <= max_x).then_some((min_x, min_y, max_x, max_y))
    }

    /// Counterfactual-proof GPU render test for `MODE_INK`, `fp14` `vertical_offset_em`, and
    /// unclipped italic overhangs: computes expected pixel bounding boxes directly on the CPU from
    /// `InkBounds` + `ShapedGlyph` coordinates and verifies the GPU-rasterized RGBA8 pixels match
    /// under BOTH `Footprint::Hardware` and `Footprint::Analytic`.
    #[test]
    fn gpu_mode_ink_baseline_zalgo_fp14_and_italic_overhang_match_cpu_bounds() {
        let gpu_context = glyph_gpu::gpu::test_device::context();
        let fonts_dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../assets/fonts");
        let (mut atlas, _primary_family) = FontChainBuilder::new()
            .fonts_dir(&fonts_dir)
            .include_ui_sans(true)
            .build()
            .expect("build FontAtlas with Noto Sans Variable");
        let noto_family = atlas.family_id(NOTO_SANS_FAMILY).expect("noto-sans");

        let mut shaper = TextShaper::new();
        let options = ShapingOptions::new();
        let regular_key = ShapingFamilyKey::new(noto_family.0 as u32, 400, false);
        let italic_key = ShapingFamilyKey::new(noto_family.0 as u32, 400, true);

        let em_size = 40.0_f32;
        let line_height = 50.0_f32;
        let baseline_y_down = 140.0_f32;
        let white = pack_srgb_rgba8([1.0, 1.0, 1.0, 1.0]);

        let mut items = Vec::new();
        let mut slots = Vec::new();

        // Helper: add one shaped line at `(origin_x, baseline_y_down)` and compute its exact CPU
        // expected pixel bounding box `[min_x, min_y_down, max_x, max_y_down]`.
        let mut add_measured_item =
            |family_key: ShapingFamilyKey, origin_x: f32, text: &str| -> (f32, f32, f32, f32) {
                let shaped = shaper.shape_line(&atlas, family_key, text, &options);
                let baseline_offset =
                    ShapedLineItemSpec::baseline_offset_for_line(&shaped, em_size, line_height);
                let origin_y_world = -(baseline_y_down - baseline_offset);
                let item_index = items.len() as u32;
                items.push(
                    ShapedLineItemSpec {
                        group_index: 0,
                        origin_x,
                        origin_y: origin_y_world,
                        origin_z: 0.0,
                        em_size,
                        line_height,
                        baseline_offset,
                    }
                    .to_item_params_gpu(),
                );
                emit_shaped_line_slots(
                    &mut atlas, &shaped, em_size, 0, 0.0, white, item_index, &mut slots,
                );

                let mut cpu_min_x = f32::INFINITY;
                let mut cpu_max_x = f32::NEG_INFINITY;
                let mut cpu_min_y_down = f32::INFINITY;
                let mut cpu_max_y_down = f32::NEG_INFINITY;
                for glyph in &shaped.glyphs {
                    if let ShapedGlyphKind::Outline {
                        font_index,
                        glyph_id,
                    } = glyph.kind
                    {
                        let slot = atlas.resolve_shaped_glyph(font_index, glyph_id);
                        if let Some(bounds) = atlas.slot_ink_bounds(slot) {
                            let glyph_x0 =
                                origin_x + (glyph.x_position_em + bounds.ink_origin_x_em) * em_size;
                            let glyph_x1 = glyph_x0 + bounds.ink_width_em * em_size;
                            let top_y_down = baseline_y_down
                                - (glyph.vertical_offset_em
                                    + bounds.ink_origin_y_em
                                    + bounds.ink_height_em)
                                    * em_size;
                            let bottom_y_down = baseline_y_down
                                - (glyph.vertical_offset_em + bounds.ink_origin_y_em) * em_size;
                            cpu_min_x = cpu_min_x.min(glyph_x0);
                            cpu_max_x = cpu_max_x.max(glyph_x1);
                            cpu_min_y_down = cpu_min_y_down.min(top_y_down);
                            cpu_max_y_down = cpu_max_y_down.max(bottom_y_down);
                        }
                    }
                }
                (cpu_min_x, cpu_min_y_down, cpu_max_x, cpu_max_y_down)
            };

        // Column 1 (x=40): Baseline + hull origin test (`"H"` sits cleanly ABOVE baseline_y_down=140).
        let expected_h = add_measured_item(regular_key, 40.0, "H");
        assert!(
            expected_h.1 < baseline_y_down - 24.0 && (expected_h.3 - baseline_y_down).abs() < 2.0,
            "expected 'H' above baseline 140, got CPU bbox {expected_h:?}"
        );

        // Column 2 (x=170): Upward fp14 Zalgo stack (`o` + 6 above acute marks rises high above baseline).
        let above_zalgo = format!("o{}", "\u{0301}".repeat(6));
        let expected_above = add_measured_item(regular_key, 170.0, &above_zalgo);
        assert!(
            expected_above.1 < baseline_y_down - 65.0,
            "expected upward Zalgo tower well above baseline, got {expected_above:?}"
        );

        // Column 3 (x=280): Downward fp14 Zalgo stack (`o` + 7 below dot marks drops well below baseline).
        let below_zalgo = format!("o{}", "\u{0323}".repeat(7));
        let expected_below = add_measured_item(regular_key, 280.0, &below_zalgo);
        assert!(
            expected_below.3 > baseline_y_down + 45.0,
            "expected downward Zalgo stack well below baseline, got {expected_below:?}"
        );

        // Column 4 (x=400): Italic `'f'` + `'j'` overhang (negative left sidebearing < 400 and
        // deep descender > baseline_y_down + 6 must render unclipped!).
        let expected_italic = add_measured_item(italic_key, 400.0, "fj");
        assert!(
            expected_italic.0 < 400.0 && expected_italic.3 > baseline_y_down + 6.0,
            "expected italic 'fj' left overhang (<400) and descender (>146), got {expected_italic:?}"
        );

        let slot_count = slots.len();
        let mut field = DerivedField::new_empty_with_capacity(slot_count.max(1), 4096, &items);
        field.resize(slot_count);
        field.write_slots_slice(0, &slots);

        let mut pipelines = DerivedPipelines::new(&gpu_context.device);
        let shared_atlas = SharedGlyphAtlas::new(
            &gpu_context.device,
            &gpu_context.queue,
            pipelines.layouts(),
            atlas,
            None,
        );
        let field_gpu = DerivedFieldGpu::new_with_layouts(
            &gpu_context.device,
            &gpu_context.queue,
            &field,
            pipelines.layouts(),
            GPU_READBACK_TIMEOUT,
        );

        for footprint in [Footprint::Hardware, Footprint::Analytic] {
            let rgba = render_shaped_scene(
                &gpu_context,
                &mut pipelines,
                &shared_atlas,
                &field_gpu,
                slot_count,
                footprint,
            );

            for (label, column_range, expected) in [
                ("baseline_H", 20u32..110, expected_h),
                ("upward_zalgo", 135..235, expected_above),
                ("downward_zalgo", 245..345, expected_below),
                ("italic_overhang_fj", 370..480, expected_italic),
            ] {
                let actual =
                    lit_pixel_bounds_in_column(&rgba, column_range.start, column_range.end)
                        .unwrap_or_else(|| {
                            panic!(
                                "{footprint:?} {label}: no lit pixels in column {column_range:?}"
                            )
                        });
                let tolerance_px = 3.0_f32;
                assert!(
                    (actual.0 as f32 - expected.0).abs() <= tolerance_px
                        && (actual.1 as f32 - expected.1).abs() <= tolerance_px
                        && (actual.2 as f32 - expected.2).abs() <= tolerance_px
                        && (actual.3 as f32 - expected.3).abs() <= tolerance_px,
                    "{footprint:?} {label}: GPU lit bbox {actual:?} did not match CPU expected bbox {expected:?} (tolerance={tolerance_px}px)"
                );
            }
        }
    }
}
