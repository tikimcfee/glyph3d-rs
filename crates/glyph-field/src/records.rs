//! The records every field mode shares: the engine's neutral 48 B glyph
//! record, the 96 B group-table row, the 80 B item-table row, the 48 B field
//! uniform, the 32 B sparse emoji atlas uniform, the 256 B GLES 3.1 dynamic
//! draw uniform, and the `glyphmap` texel packing helpers.
//!
//! Every GPU wire record carries strict 16-byte (`vec4`) alignment for uniform
//! buffers (and exact 256-byte stride for `GlesDrawUniform`), flat single-meaning
//! fields with zero union/mode aliasing, and `encase`-vs-`bytemuck` layout pins.

use bytemuck::{Pod, Zeroable};

/// Width of the 2D `glyphmap` and `curves` `Rgba32Uint` textures (in texels).
pub const GLYPH_TEX_WIDTH: u32 = 1024;

/// `glyphmap` mode tag: 4×4 banded quadratic Bézier Slug outline.
pub const GLYPH_MODE_OUTLINE: u32 = 0;
/// `glyphmap` mode tag: straight-alpha color emoji bitmap in `SparseEmojiTexture`.
pub const GLYPH_MODE_BITMAP: u32 = 1;
/// `glyphmap` mode tag: intentionally blank / suppressed glyph (vertex-culled).
pub const GLYPH_MODE_BLANK: u32 = 2;
/// `glyphmap` mode tag: full-cell procedural sprite (box drawing, blocks, braille, powerline).
pub const GLYPH_MODE_SPRITE: u32 = 3;

/// Sentinel in `glyphmap.w` for a bitmap slot that has no cell in the emoji sheet.
pub const EMOJI_NO_CELL: u32 = 0xFFFF_FFFF;

/// Pack one `glyphmap` (`Rgba32Uint`) texel:
/// - `.x`: `band_start` (texel offset into `curves`, or `0` for bitmap/blank)
/// - `.y`: `(curve_count & 0xFFFF) | ((mode & 0xFF) << 16)`
/// - `.z`: `advance_em.to_bits()` (exact IEEE-754 `f32` advance in em units)
/// - `.w`: `extra` (packed 4×`u8` tight bbox for outlines, `sparse_emoji_idx` for bitmaps,
///   or `sprite_arg` with low byte = shade/alpha weight for sprites)
#[inline]
pub const fn pack_glyphmap_texel(
    band_start: u32,
    curve_count: u32,
    mode: u32,
    advance_em: f32,
    extra: u32,
) -> [u32; 4] {
    [
        band_start,
        (curve_count & 0xFFFF) | ((mode & 0xFF) << 16),
        advance_em.to_bits(),
        extra,
    ]
}

/// Pack a tight outline bounding box `[bx0, by0, bx1, by1]` (normalized to `[0, 1]`)
/// into the `u32` carried in `glyphmap.w` (`bx0 | (by0 << 8) | (bx1 << 16) | (by1 << 24)`).
#[inline]
pub fn pack_bbox_u8(bx0: f32, by0: f32, bx1: f32, by1: f32) -> u32 {
    let q_lo = |v: f32| (v.clamp(0.0, 1.0) * 255.0).floor() as u32;
    let q_hi = |v: f32| (v.clamp(0.0, 1.0) * 255.0).ceil() as u32;
    q_lo(bx0) | (q_lo(by0) << 8) | (q_hi(bx1) << 16) | (q_hi(by1) << 24)
}

/// The engine's glyph record — 48 B, the neutral form every CPU producer
/// (`HyperLayout`'s host path, agent-session staging) emits. No mode binds it
/// directly: each mode converts it into its own slot format at upload.
#[repr(C)]
#[derive(Clone, Copy, Pod, Zeroable, encase::ShaderType)]
pub struct GlyphInstance {
    pub pos: [f32; 3],
    pub glyph_id: u32,
    pub row: u32,
    pub col: u32,
    pub color: u32, // packed RGBA8 (sRGB display values)
    pub group_id: u32,
    pub advance: f32,
    pub height: f32,
    pub flags: u32,
    pub _pad: u32,
}

/// Largest exact-integer `clip_box_id` encodable without rounding in an IEEE-754 `f32`.
pub const CLIP_BOX_ID_MAX: u32 = 1 << 24;

/// Group table row — 6 `vec4`s, 96 B, extended from the web's `GROUP_STRIDE = 5`
/// schema (`glyphVertex.js`):
/// - `cols[0]`: offset (`xyz`), unused (`w`)
/// - `cols[1]`: rotation quaternion (`xyzw`)
/// - `cols[2]`: tint color (`rgb`) + group alpha (`a`)
/// - `cols[3]`: scale (`xyz`) + `colorBlend` (`w`)
/// - `cols[4]`: `clipTop`, `clipBottom`, `clipEnabled`, `clipBoxId` (exact-int `f32`:
///   `0.0` = none, `k as f32` → `clip_boxes[k - 1]`)
/// - `cols[5]`: `bg_color` (`rgba`)
#[repr(C)]
#[derive(Clone, Copy, Debug, PartialEq, Pod, Zeroable, encase::ShaderType)]
pub struct GroupRow {
    pub cols: [[f32; 4]; 6],
}

impl GroupRow {
    /// Identity pose at `offset`: unit quat, white opaque color, unit scale,
    /// `colorBlend` 0 (multiply), clip disabled, no clip box, transparent background.
    pub fn identity(offset: [f32; 3]) -> Self {
        Self {
            cols: [
                [offset[0], offset[1], offset[2], 0.0],
                [0.0, 0.0, 0.0, 1.0],
                [1.0, 1.0, 1.0, 1.0],
                [1.0, 1.0, 1.0, 0.0],
                [0.0, 0.0, 0.0, 0.0],
                [0.0, 0.0, 0.0, 0.0], // bg_color
            ],
        }
    }

    /// Identity pose with an RGB color tint (multiplied with per-instance colors,
    /// `colorBlend` 0 = multiply, alpha 1).
    pub fn tinted(offset: [f32; 3], rgb: [f32; 3]) -> Self {
        let mut g = Self::identity(offset);
        g.cols[2] = [rgb[0], rgb[1], rgb[2], 1.0];
        g
    }

    /// Pure TRS group row with tint/opacity (used by Stage 3D slabs and HUD layers).
    pub fn from_trs(
        translation: [f32; 3],
        quat_xyzw: [f32; 4],
        scale: [f32; 3],
        color_rgba: [f32; 4],
    ) -> Self {
        Self {
            cols: [
                [translation[0], translation[1], translation[2], 0.0],
                quat_xyzw,
                color_rgba,
                [scale[0], scale[1], scale[2], 0.0],
                [0.0, 0.0, 0.0, 0.0],
                [0.0, 0.0, 0.0, 0.0],
            ],
        }
    }

    /// Assign an oriented 3D clip box index (`0` = none, `k` → `clip_boxes[k - 1]`).
    /// Stored as an exact-integer `f32` in `cols[4][3]` (avoids denormal FTZ from `bitcast`).
    pub fn set_clip_box_id(&mut self, id: u32) {
        debug_assert!(
            id <= CLIP_BOX_ID_MAX,
            "clip_box_id {id} exceeds exact f32 integer range {CLIP_BOX_ID_MAX}"
        );
        self.cols[4][3] = id.min(CLIP_BOX_ID_MAX) as f32;
    }

    /// The oriented 3D clip box index (`0` = none, `k` → `clip_boxes[k - 1]`).
    #[inline]
    pub fn clip_box_id(&self) -> u32 {
        self.cols[4][3].max(0.0).round() as u32
    }
}

impl Default for GroupRow {
    fn default() -> Self {
        Self::identity([0.0, 0.0, 0.0])
    }
}

/// One glyph's full placement, mode-neutral — what an edit verb writes.
///
/// Every mode must accept it for any slot (the addressability invariant): a
/// mode that stores less than this per glyph is responsible for making the
/// write take effect anyway (e.g. by promoting the glyph to an override).
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct GlyphPlacement {
    /// Glyph-local position (the group's TRS applies on top).
    pub position: [f32; 3],
    pub glyph_id: u32,
    /// Packed RGBA8 (sRGB display values).
    pub color: u32,
    /// The group row the glyph draws with.
    pub group_id: u32,
    /// The item-table row the glyph belongs to — its view (Derived's item
    /// lane, which y and z derive from).
    pub item: u32,
    pub advance: f32,
    pub height: f32,
}

/// A record in the line table: maps a logical line index to its item index and folded row.
#[repr(C)]
#[derive(Clone, Copy, Debug, PartialEq, Eq, Pod, Zeroable, encase::ShaderType)]
pub struct LineRecord {
    pub item_idx: u32,
    pub row: u32,
}

/// "No item": a group row no single item draws with, in a field's
/// group → item map.
pub const NO_ITEM: u32 = u32::MAX;

/// [`ItemParamsGpu::flags`]: paginated 3D repo layout (`page_rows`/`pages_wide`/`page_cols`).
pub const ITEM_FLAG_HAS_PAGE: u32 = 1 << 0;
/// [`ItemParamsGpu::flags`]: row `y` is the top edge of the cell (`+Y up`, row descends
/// by `line_height`), instead of center-anchored (`y - 0.5 * h`). Used by terminals & `UiText`.
pub const ITEM_FLAG_TOP_ANCHORED: u32 = 1 << 1;
/// [`ItemParamsGpu::flags`]: fit `MODE_BITMAP` color emoji aspect-true and centered inside
/// the cell box using `EmojiAtlasParams::cell_size` instead of a square `glyph_h × glyph_h` quad.
pub const ITEM_FLAG_ASPECT_EMOJI: u32 = 1 << 2;

/// Layout parameters per item (file, terminal grid, or UI text block) on the GPU —
/// flat 80 B (`5 × vec4`, align 4, zero aliased fields).
///
/// Every field has a single unconditional meaning with neutral defaults:
/// - `origin_x` (`0.0` default): added unconditionally to `DerivedSlot::x`.
/// - `cell_w` (`0.0` default): when `> 0.0`, quad width is `span_cols * cell_w`;
///   when `== 0.0`, quad width is `advance * glyph_h`.
/// - `glyph_h` (`1.0` default): outline quad height (`1.0` for repos, fitted `nat_h`
///   for terminals, `font_px` for `UiText`). Sprites (`MODE_SPRITE`) always span full
///   `line_height` for crack-free cell joins.
/// - `glyph_y_off` (`0.0` default): top vertical inset inside `line_height` when
///   [`ITEM_FLAG_TOP_ANCHORED`] is set.
#[repr(C)]
#[derive(Clone, Copy, Debug, PartialEq, Pod, Zeroable, encase::ShaderType)]
pub struct ItemParamsGpu {
    pub line_height: f32,
    pub origin_y: f32,
    pub origin_z: f32,
    pub z_step: f32,
    pub z_step_lo: f32,
    pub band_stride_y: f32,
    pub depth_per_band: f32,
    pub depth_per_col: f32,
    pub page_rows: i32,
    pub pages_wide: i32,
    pub page_cols: i32,
    pub scroll_rows: i32,
    /// Bitmask of [`ITEM_FLAG_HAS_PAGE`], [`ITEM_FLAG_TOP_ANCHORED`], [`ITEM_FLAG_ASPECT_EMOJI`].
    pub flags: u32,
    pub line_height_lo: f32,
    /// The item's group row: what a Derived slot's lane resolves to when it
    /// carries no override.
    pub group: u32,
    /// Unconditional horizontal origin added to every slot's `x` (0.0 for repos,
    /// `content.x` for terminals, `pos[0]` for `UiText`).
    pub origin_x: f32,
    /// Fixed cell column width (`> 0.0` snaps quad width to `span_cols * cell_w`;
    /// `0.0` uses `advance * glyph_h`).
    pub cell_w: f32,
    /// Outline quad height in local units (`1.0` for repos, fitted `nat_h` for
    /// terminals, `font_px` for `UiText`).
    pub glyph_h: f32,
    /// Top vertical inset inside `line_height` for fitted outlines (0.0 for repos/`UiText`).
    pub glyph_y_off: f32,
    pub _pad0: u32,
}

impl Default for ItemParamsGpu {
    fn default() -> Self {
        Self {
            line_height: 1.0,
            origin_y: 0.0,
            origin_z: 0.0,
            z_step: 0.0,
            z_step_lo: 0.0,
            band_stride_y: 0.0,
            depth_per_band: 0.0,
            depth_per_col: 0.0,
            page_rows: 0,
            pages_wide: 0,
            page_cols: 0,
            scroll_rows: 0,
            flags: 0,
            line_height_lo: 0.0,
            group: 0,
            origin_x: 0.0,
            cell_w: 0.0,
            glyph_h: 1.0,
            glyph_y_off: 0.0,
            _pad0: 0,
        }
    }
}

impl ItemParamsGpu {
    /// True if this item uses paginated 3D band/column folding ([`ITEM_FLAG_HAS_PAGE`]).
    #[inline]
    pub const fn has_page(&self) -> bool {
        (self.flags & ITEM_FLAG_HAS_PAGE) != 0
    }

    /// True if row `y` is the top edge of the cell ([`ITEM_FLAG_TOP_ANCHORED`]).
    #[inline]
    pub const fn top_anchored(&self) -> bool {
        (self.flags & ITEM_FLAG_TOP_ANCHORED) != 0
    }

    /// True if color emoji bitmaps fit aspect-true inside the cell ([`ITEM_FLAG_ASPECT_EMOJI`]).
    #[inline]
    pub const fn aspect_emoji(&self) -> bool {
        (self.flags & ITEM_FLAG_ASPECT_EMOJI) != 0
    }

    /// Construct an item for a fixed cell-grid terminal (top-anchored, aspect-true emoji).
    #[expect(
        clippy::too_many_arguments,
        reason = "flat constructor mirroring the terminal grid geometry parameters"
    )]
    pub fn terminal(
        group: u32,
        origin_x: f32,
        origin_y: f32,
        origin_z: f32,
        cell_w: f32,
        cell_h: f32,
        glyph_h: f32,
        glyph_y_off: f32,
    ) -> Self {
        Self {
            line_height: cell_h,
            origin_y,
            origin_z,
            flags: ITEM_FLAG_TOP_ANCHORED | ITEM_FLAG_ASPECT_EMOJI,
            group,
            origin_x,
            cell_w,
            glyph_h,
            glyph_y_off,
            ..Self::default()
        }
    }

    /// Construct an item for proportional / scaled UI text (`cell_w = 0.0`, top-anchored,
    /// aspect-true emoji).
    pub fn ui_text(group: u32, origin_x: f32, origin_y: f32, origin_z: f32, font_px: f32) -> Self {
        Self {
            line_height: font_px,
            origin_y,
            origin_z,
            flags: ITEM_FLAG_TOP_ANCHORED | ITEM_FLAG_ASPECT_EMOJI,
            group,
            origin_x,
            cell_w: 0.0,
            glyph_h: font_px,
            glyph_y_off: 0.0,
            ..Self::default()
        }
    }
}

/// [`FieldParams::flags`]: render target is sRGB (apply IEC 61966-2-1 EOTF and
/// perceptual `text_gamma`).
pub const FIELD_FLAG_TARGET_SRGB: u32 = 1 << 0;
/// [`FieldParams::flags`]: output constant additive overdraw heat instead of glyph ink.
pub const FIELD_FLAG_DEBUG_OVERDRAW: u32 = 1 << 1;
/// [`FieldParams::flags`]: apply `sqrt(cov)` when baking into an `R8Unorm` glyph cache
/// (only when `FIELD_FLAG_TARGET_SRGB` is unset).
pub const FIELD_FLAG_BAKE_SQRT: u32 = 1 << 2;

/// Per-pass glyph rendering parameters — 48 B (`3 × vec4`, strict 16-byte uniform alignment),
/// bound at `@group(0) @binding(1)`.
#[repr(C)]
#[derive(Clone, Copy, Debug, PartialEq, Pod, Zeroable, encase::ShaderType)]
pub struct FieldParams {
    /// Group table row count (OOB group ids vertex-cull).
    pub max_groups: u32,
    /// Greeking mode: `0` = disabled (Stage terminals/UI), `1` = smooth blend (repo default),
    /// `2` = hard bypass.
    pub greek_mode: u32,
    /// Bitmask of [`FIELD_FLAG_TARGET_SRGB`], [`FIELD_FLAG_DEBUG_OVERDRAW`],
    /// [`FIELD_FLAG_BAKE_SQRT`].
    pub flags: u32,
    pub _pad0: u32,
    /// Minification stroke fattening half-width at full zoom-out (`GLYPH_LOD_DEFAULTS`).
    pub dilate_px: f32,
    /// Minification AA ramp widening factor.
    pub soften: f32,
    /// Minification fuzz onset footprint.
    pub min_lo: f32,
    /// Minification fuzz full footprint.
    pub min_hi: f32,
    /// On-screen glyph px/em onset for Greeking (default `10.0`).
    pub greek_onset_px: f32,
    /// Luminance-aware perceptual text gamma (`<= 0.0` or `1.0` = neutral).
    pub text_gamma: f32,
    /// Reconstruction filter width scale (`<= 0.0` or `1.0` = neutral).
    pub text_softness: f32,
    pub _pad1: u32,
}

impl Default for FieldParams {
    fn default() -> Self {
        Self {
            max_groups: 1,
            greek_mode: 1,
            flags: FIELD_FLAG_TARGET_SRGB,
            _pad0: 0,
            dilate_px: 0.75,
            soften: 0.45,
            min_lo: 0.06,
            min_hi: 0.20,
            greek_onset_px: 10.0,
            text_gamma: 1.0,
            text_softness: 1.0,
            _pad1: 0,
        }
    }
}

impl FieldParams {
    /// Preset for Stage terminals and UI text (Greeking disabled, minification widening off).
    pub fn stage(max_groups: u32, target_srgb: bool, text_gamma: f32, text_softness: f32) -> Self {
        Self {
            max_groups: max_groups.max(1),
            greek_mode: 0,
            flags: if target_srgb {
                FIELD_FLAG_TARGET_SRGB
            } else {
                0
            },
            _pad0: 0,
            dilate_px: 0.0,
            soften: 0.0,
            min_lo: 0.0,
            min_hi: 0.0,
            greek_onset_px: 0.0,
            text_gamma,
            text_softness,
            _pad1: 0,
        }
    }
}

/// Uniform buffer payload describing the live `SparseEmojiTexture` grid geometry —
/// 32 B (`2 × vec4`, strict 16-byte uniform alignment), bound at `@group(1) @binding(4)`.
///
/// Field-for-field identical to `glyph_text::EmojiAtlasParams` so `glyph-text` can
/// re-export this definition directly.
#[repr(C)]
#[derive(Copy, Clone, Debug, PartialEq, Pod, Zeroable, encase::ShaderType)]
pub struct EmojiAtlasParams {
    /// Cell width and height in texels (e.g. `[136, 128]`; `[0, 0]` while placeholder).
    pub cell_size: [u32; 2],
    /// Cells per row (`0` while placeholder is bound).
    pub cols: u32,
    /// Rows per array layer (`0` while placeholder is bound).
    pub rows: u32,
    /// Layer width and height in texels as `f32` (`[1.0, 1.0]` while placeholder).
    pub layer_size: [f32; 2],
    /// Allocated texture array layers (`0` while placeholder).
    pub layers: u32,
    /// Mip levels per layer (`1` while placeholder, `4` for 136×128).
    pub mip_levels: u32,
}

impl Default for EmojiAtlasParams {
    fn default() -> Self {
        Self {
            cell_size: [0, 0],
            cols: 0,
            rows: 0,
            layer_size: [1.0, 1.0],
            layers: 0,
            mip_levels: 1,
        }
    }
}

/// Dynamic uniform slice for the GLES 3.1 zero-storage-buffer downlevel path —
/// exact 256 B (`16 × vec4`, matching WebGPU/GLES `min_uniform_buffer_offset_alignment = 256`).
///
/// Layout: `GroupRow` (96 B) + `ItemParamsGpu` (80 B) + `clip_box` (64 B) + `meta` (16 B) = 256 B.
#[repr(C)]
#[derive(Clone, Copy, Debug, PartialEq, Pod, Zeroable, encase::ShaderType)]
pub struct GlesDrawUniform {
    /// The draw's group transform, tint, alpha, Y clip, and bg color (96 B, offset 0).
    pub group: GroupRow,
    /// The draw's item layout parameters (80 B, offset 96).
    pub item: ItemParamsGpu,
    /// Oriented 3D clip box (`clip_box * vec4(world, 1.0)` in `[-1, 1]^3`, 64 B, offset 176).
    pub clip_box: [f32; 16],
    /// `[has_clip_box, group_id, _pad0, _pad1]` (16 B, offset 240).
    pub draw_meta: [u32; 4],
}

impl Default for GlesDrawUniform {
    fn default() -> Self {
        Self {
            group: GroupRow::default(),
            item: ItemParamsGpu::default(),
            clip_box: [
                1.0, 0.0, 0.0, 0.0, //
                0.0, 1.0, 0.0, 0.0, //
                0.0, 0.0, 1.0, 0.0, //
                0.0, 0.0, 0.0, 1.0,
            ],
            draw_meta: [0; 4],
        }
    }
}

impl GlesDrawUniform {
    /// Build a draw uniform slice for one GLES 3.1 draw call.
    pub fn new(
        group: GroupRow,
        item: ItemParamsGpu,
        clip_box: Option<[f32; 16]>,
        group_id: u32,
    ) -> Self {
        let (has_clip, mat) = match clip_box {
            Some(m) => (1u32, m),
            None => (0u32, Self::default().clip_box),
        };
        Self {
            group,
            item,
            clip_box: mat,
            draw_meta: [has_clip, group_id, 0, 0],
        }
    }

    /// Compute the byte stride between entries in a dynamic uniform ring buffer for a
    /// device's `min_uniform_buffer_offset_alignment`.
    #[inline]
    pub const fn aligned_stride(min_uniform_offset_alignment: u32) -> u32 {
        let base = std::mem::size_of::<Self>() as u32;
        let align = if min_uniform_offset_alignment == 0 {
            256
        } else {
            min_uniform_offset_alignment
        };
        base.div_ceil(align) * align
    }
}

const _: () = {
    assert!(std::mem::size_of::<GlyphInstance>() == 48);
    assert!(std::mem::size_of::<GroupRow>() == 96);
    assert!(std::mem::size_of::<LineRecord>() == 8);
    assert!(std::mem::size_of::<ItemParamsGpu>() == 80);
    assert!(std::mem::size_of::<FieldParams>() == 48);
    assert!(std::mem::size_of::<EmojiAtlasParams>() == 32);
    assert!(std::mem::size_of::<GlesDrawUniform>() == 256);
};

#[cfg(test)]
mod layout_tests {
    use super::*;
    use encase::{ShaderSize, ShaderType};

    #[test]
    fn glyph_instance_size_and_offsets() {
        assert_eq!(<GlyphInstance as ShaderSize>::SHADER_SIZE.get(), 48);
        assert_eq!(std::mem::size_of::<GlyphInstance>(), 48);
        let expected = [
            ("pos", 0),
            ("glyph_id", 12),
            ("row", 16),
            ("col", 20),
            ("color", 24),
            ("group_id", 28),
            ("advance", 32),
            ("height", 36),
            ("flags", 40),
            ("_pad", 44),
        ];
        for (i, (name, off)) in expected.iter().enumerate() {
            assert_eq!(
                GlyphInstance::METADATA.offset(i),
                *off as u64,
                "field {name} offset"
            );
        }
    }

    #[test]
    fn group_row_size_offsets_and_clip_box_id() {
        assert_eq!(<GroupRow as ShaderSize>::SHADER_SIZE.get(), 96);
        assert_eq!(std::mem::size_of::<GroupRow>(), 96);
        assert_eq!(GroupRow::METADATA.offset(0), 0);
        let mut g = GroupRow::identity([1.0, 2.0, 3.0]);
        assert_eq!(g.clip_box_id(), 0);
        for id in [1u32, 7, 1024, 65_535, CLIP_BOX_ID_MAX] {
            g.set_clip_box_id(id);
            assert_eq!(g.clip_box_id(), id);
        }
    }

    #[test]
    fn item_params_gpu_size_and_offsets() {
        assert_eq!(<ItemParamsGpu as ShaderSize>::SHADER_SIZE.get(), 80);
        assert_eq!(std::mem::size_of::<ItemParamsGpu>(), 80);
        assert_eq!(std::mem::size_of::<ItemParamsGpu>() % 16, 0);
        let expected = [
            ("line_height", 0),
            ("origin_y", 4),
            ("origin_z", 8),
            ("z_step", 12),
            ("z_step_lo", 16),
            ("band_stride_y", 20),
            ("depth_per_band", 24),
            ("depth_per_col", 28),
            ("page_rows", 32),
            ("pages_wide", 36),
            ("page_cols", 40),
            ("scroll_rows", 44),
            ("flags", 48),
            ("line_height_lo", 52),
            ("group", 56),
            ("origin_x", 60),
            ("cell_w", 64),
            ("glyph_h", 68),
            ("glyph_y_off", 72),
            ("_pad0", 76),
        ];
        for (i, (name, off)) in expected.iter().enumerate() {
            assert_eq!(
                ItemParamsGpu::METADATA.offset(i),
                *off as u64,
                "ItemParamsGpu.{name} offset"
            );
        }
    }

    #[test]
    fn field_params_size_and_offsets() {
        assert_eq!(<FieldParams as ShaderSize>::SHADER_SIZE.get(), 48);
        assert_eq!(std::mem::size_of::<FieldParams>(), 48);
        assert_eq!(std::mem::size_of::<FieldParams>() % 16, 0);
        let expected = [
            ("max_groups", 0),
            ("greek_mode", 4),
            ("flags", 8),
            ("_pad0", 12),
            ("dilate_px", 16),
            ("soften", 20),
            ("min_lo", 24),
            ("min_hi", 28),
            ("greek_onset_px", 32),
            ("text_gamma", 36),
            ("text_softness", 40),
            ("_pad1", 44),
        ];
        for (i, (name, off)) in expected.iter().enumerate() {
            assert_eq!(
                FieldParams::METADATA.offset(i),
                *off as u64,
                "FieldParams.{name} offset"
            );
        }
    }

    #[test]
    fn emoji_atlas_params_size_and_offsets() {
        assert_eq!(<EmojiAtlasParams as ShaderSize>::SHADER_SIZE.get(), 32);
        assert_eq!(std::mem::size_of::<EmojiAtlasParams>(), 32);
        assert_eq!(std::mem::size_of::<EmojiAtlasParams>() % 16, 0);
        let expected = [
            ("cell_size", 0),
            ("cols", 8),
            ("rows", 12),
            ("layer_size", 16),
            ("layers", 24),
            ("mip_levels", 28),
        ];
        for (i, (name, off)) in expected.iter().enumerate() {
            assert_eq!(
                EmojiAtlasParams::METADATA.offset(i),
                *off as u64,
                "EmojiAtlasParams.{name} offset"
            );
        }
    }

    #[test]
    fn gles_draw_uniform_size_and_offsets() {
        assert_eq!(<GlesDrawUniform as ShaderSize>::SHADER_SIZE.get(), 256);
        assert_eq!(std::mem::size_of::<GlesDrawUniform>(), 256);
        assert_eq!(GlesDrawUniform::aligned_stride(256), 256);
        assert_eq!(GlesDrawUniform::aligned_stride(512), 512);
        let expected = [
            ("group", 0),
            ("item", 96),
            ("clip_box", 176),
            ("draw_meta", 240),
        ];
        for (i, (name, off)) in expected.iter().enumerate() {
            assert_eq!(
                GlesDrawUniform::METADATA.offset(i),
                *off as u64,
                "GlesDrawUniform.{name} offset"
            );
        }
    }

    #[test]
    fn encase_bytes_match_bytemuck() {
        let inst = GlyphInstance {
            pos: [1.5, -2.25, 3.75],
            glyph_id: 0xAABBCCDD,
            row: 0x11223344,
            col: 0x55667788,
            color: 0xDEADBEEF,
            group_id: 7,
            advance: 0.529_741_4,
            height: 1.0,
            flags: 0x80000001,
            _pad: 0x42424242,
        };
        let mut buf = Vec::<u8>::new();
        encase::StorageBuffer::new(&mut buf).write(&inst).unwrap();
        assert_eq!(&buf[..], bytemuck::bytes_of(&inst), "GlyphInstance bytes");

        let row = GroupRow {
            cols: [
                [1.0, 2.0, 3.0, 4.0],
                [0.0, 0.0, 0.0, 1.0],
                [0.25, 0.5, 0.75, 1.0],
                [2.0, 2.0, 2.0, 0.0],
                [-1.0, -2.0, 1e10, 3.0],
                [0.1, 0.2, 0.3, 0.4],
            ],
        };
        buf.clear();
        encase::StorageBuffer::new(&mut buf).write(&row).unwrap();
        assert_eq!(&buf[..], bytemuck::bytes_of(&row), "GroupRow bytes");

        let line = LineRecord {
            item_idx: 42,
            row: 100,
        };
        buf.clear();
        encase::StorageBuffer::new(&mut buf).write(&line).unwrap();
        assert_eq!(&buf[..], bytemuck::bytes_of(&line), "LineRecord bytes");

        let item = ItemParamsGpu {
            line_height: 18.0,
            origin_y: -32.0,
            origin_z: 0.5,
            z_step: 0.05,
            z_step_lo: 0.001,
            band_stride_y: 110.0,
            depth_per_band: 0.25,
            depth_per_col: 0.125,
            page_rows: 100,
            pages_wide: 4,
            page_cols: 80,
            scroll_rows: 3,
            flags: ITEM_FLAG_HAS_PAGE | ITEM_FLAG_ASPECT_EMOJI,
            line_height_lo: 0.0001,
            group: 7,
            origin_x: 12.5,
            cell_w: 9.0,
            glyph_h: 15.0,
            glyph_y_off: 1.5,
            _pad0: 0,
        };
        buf.clear();
        encase::StorageBuffer::new(&mut buf).write(&item).unwrap();
        assert_eq!(&buf[..], bytemuck::bytes_of(&item), "ItemParamsGpu bytes");

        let fp = FieldParams {
            max_groups: 32,
            greek_mode: 1,
            flags: FIELD_FLAG_TARGET_SRGB | FIELD_FLAG_DEBUG_OVERDRAW,
            _pad0: 0,
            dilate_px: 0.75,
            soften: 0.45,
            min_lo: 0.06,
            min_hi: 0.20,
            greek_onset_px: 10.0,
            text_gamma: 1.15,
            text_softness: 0.95,
            _pad1: 0,
        };
        buf.clear();
        encase::StorageBuffer::new(&mut buf).write(&fp).unwrap();
        assert_eq!(&buf[..], bytemuck::bytes_of(&fp), "FieldParams bytes");

        let ep = EmojiAtlasParams {
            cell_size: [136, 128],
            cols: 8,
            rows: 4,
            layer_size: [1088.0, 512.0],
            layers: 2,
            mip_levels: 4,
        };
        buf.clear();
        encase::StorageBuffer::new(&mut buf).write(&ep).unwrap();
        assert_eq!(&buf[..], bytemuck::bytes_of(&ep), "EmojiAtlasParams bytes");

        let gles = GlesDrawUniform::new(row, item, None, 7);
        buf.clear();
        encase::StorageBuffer::new(&mut buf).write(&gles).unwrap();
        assert_eq!(buf.len(), 256);
        assert_eq!(&buf[..], bytemuck::bytes_of(&gles), "GlesDrawUniform bytes");
    }

    #[test]
    fn glyphmap_texel_and_bbox_packing_round_trip() {
        let bbox = pack_bbox_u8(0.1, 0.2, 0.85, 0.95);
        let t = pack_glyphmap_texel(1234, 42, GLYPH_MODE_OUTLINE, 0.6, bbox);
        assert_eq!(t[0], 1234);
        assert_eq!(t[1] & 0xFFFF, 42);
        assert_eq!((t[1] >> 16) & 0xFF, GLYPH_MODE_OUTLINE);
        assert_eq!(f32::from_bits(t[2]), 0.6);
        assert_eq!(t[3], bbox);
        assert!((bbox & 0xFF) as f32 / 255.0 <= 0.1);
        assert!(((bbox >> 16) & 0xFF) as f32 / 255.0 >= 0.85);
    }
}
