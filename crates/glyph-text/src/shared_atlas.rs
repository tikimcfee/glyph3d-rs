//! Single shared GPU glyph + sparse colour-emoji atlas owner (`@group(1)`).
//!
//! [`SharedGlyphAtlas`] replaces the legacy per-renderer `AtlasGpu` (361 MiB eager emoji
//! texture + duplicate curves/glyphmap per `GlyphRenderer` / `WorldFieldHost` /
//! `StageCompositor`) with ONE reusable GPU owner shared across repos, 3D worlds, agent
//! sessions, Stage terminals, and UI text:
//!
//! - Owns [`FontAtlas`] + 4×4 [`BandedSlugBuffer`] + optional `Arc<SparseEmojiSource>`
//! - Owns GPU `glyphmap` (`Rgba32Uint`), 4×4 banded `curves` (`Rgba32Uint`),
//!   [`SparseEmojiTexture`] (`Rgba8UnormSrgb D2Array`, 4 B placeholder at boot), and the
//!   rebindable `@group(1)` [`wgpu::BindGroup`] (0 storage buffers — desktop & GLES 3.1 safe)
//! - Tracks monotonic [`SharedGlyphAtlas::generation`] incremented strictly when any texture
//!   view changes and the `@group(1)` bind group is rebuilt
//! - [`SharedGlyphAtlas::sync`] is an O(1) lock-free no-op when neither `FontAtlas` nor
//!   `SparseEmojiSource` has pending changes.

use std::ops::Range;
use std::sync::Arc;

use glyph_field::{EmojiAtlasParams, FieldAtlasResources, FieldLayouts};
use glyph_font::{
    BandedSlugBuffer, FontAtlas, Slot, TextureBacking, TextureDirty, TEXTURE_WIDTH, U32S_PER_TEXEL,
};

use crate::sparse_emoji::{SparseEmojiSource, SparseEmojiTexture};
use crate::trie_snapshot::slot_ink_table;

/// Bytes per `RGBA32Uint` texel (`4 × u32`).
const BYTES_PER_TEXEL: u32 = U32S_PER_TEXEL * 4;

/// Initial row capacity for the banded `curves` texture (4 rows = 4,096 texels = 64 KiB).
const INITIAL_CURVE_ROWS: u32 = 4;

/// Initial minimum row capacity for the banded `glyphmap` texture (2 rows = 2,048 slots = 32 KiB).
const INITIAL_MAP_ROWS: u32 = 2;

/// Reusable GPU owner of the unified `@group(1)` glyph + sparse emoji atlas.
///
/// Created once per application / device and shared across `GlyphRenderer`, `StageCompositor`,
/// `WorldFieldHost`, and `Scene3DProvider`. Call [`Self::sync`] before encoding render passes
/// that reference [`Self::bind_group`].
pub struct SharedGlyphAtlas {
    font_atlas: FontAtlas,
    banded: BandedSlugBuffer,
    emoji_source: Option<Arc<SparseEmojiSource>>,
    /// High-water mark of `font_atlas.slot_count()` synced into `banded`.
    synced_slots: u32,
    glyphmap_tex: wgpu::Texture,
    glyphmap_view: wgpu::TextureView,
    glyphmap_dims: (u32, u32),
    curves_tex: wgpu::Texture,
    curves_view: wgpu::TextureView,
    curves_dims: (u32, u32),
    emoji_tex: SparseEmojiTexture,
    bind_group: wgpu::BindGroup,
    generation: u64,
}

impl SharedGlyphAtlas {
    /// Allocate GPU textures and the initial `@group(1)` bind group for `font_atlas` and optional
    /// `emoji_source`.
    ///
    /// If `emoji_source` is `Some` and `font_atlas` does not yet have an emoji source attached,
    /// `emoji_source` is attached automatically. Any slots already allocated in `font_atlas` and
    /// any cells already decoded in `emoji_source` are uploaded immediately.
    pub fn new(
        device: &wgpu::Device,
        queue: &wgpu::Queue,
        layouts: &FieldLayouts,
        mut font_atlas: FontAtlas,
        emoji_source: Option<Arc<SparseEmojiSource>>,
    ) -> Self {
        if let Some(ref src) = emoji_source {
            if !font_atlas.has_emoji_source() {
                font_atlas
                    .set_emoji_source(Some(Arc::clone(src) as Arc<dyn glyph_font::EmojiSource>));
            }
        }

        let initial_slots = font_atlas.slot_count();
        let map_rows = initial_slots
            .div_ceil(TEXTURE_WIDTH)
            .next_power_of_two()
            .max(INITIAL_MAP_ROWS);
        let mut banded = BandedSlugBuffer::new(INITIAL_CURVE_ROWS, map_rows);
        if initial_slots > 0 {
            let _ = banded.sync_slots(&font_atlas, 0..initial_slots);
        }
        // Drain any pre-existing dirty markers on `font_atlas` since we just synced `0..initial_slots`.
        let _ = font_atlas.take_dirty();

        let gm_backing = banded.glyphmap_texture();
        let (glyphmap_tex, glyphmap_view, glyphmap_dims) =
            create_uint_texture(device, queue, "shared glyphmap", gm_backing);

        let cv_backing = banded.curve_texture();
        let (curves_tex, curves_view, curves_dims) =
            create_uint_texture(device, queue, "shared banded curves", cv_backing);

        let mut emoji_tex = SparseEmojiTexture::new(device, queue);
        if let Some(ref src) = emoji_source {
            let _ = emoji_tex.sync(device, queue, src);
        }

        let bind_group =
            build_atlas_bind_group(device, layouts, &glyphmap_view, &curves_view, &emoji_tex);

        Self {
            font_atlas,
            banded,
            emoji_source,
            synced_slots: initial_slots,
            glyphmap_tex,
            glyphmap_view,
            glyphmap_dims,
            curves_tex,
            curves_view,
            curves_dims,
            emoji_tex,
            bind_group,
            generation: 1,
        }
    }

    /// Incrementally synchronize newly encoded [`FontAtlas`] slots (via 4×4 [`BandedSlugBuffer`])
    /// and newly decoded [`SparseEmojiSource`] cells onto the GPU.
    ///
    /// - O(1) fast path when neither `FontAtlas` nor `SparseEmojiSource` changed (returns `false`,
    ///   zero GPU uploads, zero allocations, lock-free emoji revision check).
    /// - Uploads only dirty texel rectangles when textures do not grow.
    /// - Recreates GPU textures only when a backing buffer grows, rebuilding `@group(1)`
    ///   [`Self::bind_group`] and bumping [`Self::generation`] **only** when any texture view
    ///   changed.
    /// - Returns `true` iff `@group(1)` was rebuilt (signaling callers that cache their own
    ///   `@group(1)` bind groups to refresh).
    pub fn sync(
        &mut self,
        device: &wgpu::Device,
        queue: &wgpu::Queue,
        layouts: &FieldLayouts,
    ) -> bool {
        let dirty = self.font_atlas.take_dirty();
        let slot_count = self.font_atlas.slot_count();
        let slot_range = merge_slot_ranges(
            dirty.glyphmap.texel_range,
            (slot_count > self.synced_slots).then_some(self.synced_slots..slot_count),
        );
        let emoji_dirty = self
            .emoji_source
            .as_ref()
            .is_some_and(|src| src.revision() != self.emoji_tex.revision());

        if slot_range.is_none() && !emoji_dirty {
            return false;
        }

        let mut rebind = false;

        if let Some(range) = slot_range {
            let banded_dirty = self.banded.sync_slots(&self.font_atlas, range);
            self.synced_slots = self.synced_slots.max(slot_count);

            if banded_dirty.curves.is_dirty()
                && sync_uint_texture(
                    device,
                    queue,
                    "shared banded curves",
                    &banded_dirty.curves,
                    self.banded.curve_texture(),
                    &mut self.curves_tex,
                    &mut self.curves_view,
                    &mut self.curves_dims,
                )
            {
                rebind = true;
            }
            if banded_dirty.glyphmap.is_dirty()
                && sync_uint_texture(
                    device,
                    queue,
                    "shared glyphmap",
                    &banded_dirty.glyphmap,
                    self.banded.glyphmap_texture(),
                    &mut self.glyphmap_tex,
                    &mut self.glyphmap_view,
                    &mut self.glyphmap_dims,
                )
            {
                rebind = true;
            }
        }

        if let Some(ref src) = self.emoji_source {
            if self.emoji_tex.sync(device, queue, src) {
                rebind = true;
            }
        }

        if rebind {
            self.bind_group = build_atlas_bind_group(
                device,
                layouts,
                &self.glyphmap_view,
                &self.curves_view,
                &self.emoji_tex,
            );
            self.generation += 1;
        }

        rebind
    }

    /// Replace the owned [`FontAtlas`] (e.g. after a runtime font-weight or family-chain reload),
    /// preserving the existing [`SparseEmojiSource`] and [`SparseEmojiTexture`] while re-uploading
    /// the fresh banded Slug buffers and bumping [`Self::generation`].
    pub fn replace_font_atlas(
        &mut self,
        device: &wgpu::Device,
        queue: &wgpu::Queue,
        layouts: &FieldLayouts,
        mut font_atlas: FontAtlas,
    ) {
        if let Some(ref src) = self.emoji_source {
            if !font_atlas.has_emoji_source() {
                font_atlas
                    .set_emoji_source(Some(Arc::clone(src) as Arc<dyn glyph_font::EmojiSource>));
            }
        }
        let initial_slots = font_atlas.slot_count();
        let map_rows = initial_slots
            .div_ceil(TEXTURE_WIDTH)
            .next_power_of_two()
            .max(INITIAL_MAP_ROWS);
        let mut banded = BandedSlugBuffer::new(INITIAL_CURVE_ROWS, map_rows);
        if initial_slots > 0 {
            let _ = banded.sync_slots(&font_atlas, 0..initial_slots);
        }
        let _ = font_atlas.take_dirty();

        let (glyphmap_tex, glyphmap_view, glyphmap_dims) =
            create_uint_texture(device, queue, "shared glyphmap", banded.glyphmap_texture());
        let (curves_tex, curves_view, curves_dims) = create_uint_texture(
            device,
            queue,
            "shared banded curves",
            banded.curve_texture(),
        );
        if let Some(ref src) = self.emoji_source {
            let _ = self.emoji_tex.sync(device, queue, src);
        }

        self.font_atlas = font_atlas;
        self.banded = banded;
        self.synced_slots = initial_slots;
        self.glyphmap_tex = glyphmap_tex;
        self.glyphmap_view = glyphmap_view;
        self.glyphmap_dims = glyphmap_dims;
        self.curves_tex = curves_tex;
        self.curves_view = curves_view;
        self.curves_dims = curves_dims;
        self.bind_group = build_atlas_bind_group(
            device,
            layouts,
            &self.glyphmap_view,
            &self.curves_view,
            &self.emoji_tex,
        );
        self.generation += 1;
    }

    /// Borrow the underlying [`FontAtlas`].
    #[inline]
    pub fn font_atlas(&self) -> &FontAtlas {
        &self.font_atlas
    }

    /// Mutably borrow the underlying [`FontAtlas`] (call [`Self::sync`] afterwards to upload new
    /// slots to the GPU).
    #[inline]
    pub fn font_atlas_mut(&mut self) -> &mut FontAtlas {
        &mut self.font_atlas
    }

    /// Borrow the CPU-side 4×4 [`BandedSlugBuffer`].
    #[inline]
    pub fn banded(&self) -> &BandedSlugBuffer {
        &self.banded
    }

    /// Borrow the attached [`SparseEmojiSource`], if any.
    #[inline]
    pub fn emoji_source(&self) -> Option<&Arc<SparseEmojiSource>> {
        self.emoji_source.as_ref()
    }

    /// Borrow the GPU [`SparseEmojiTexture`].
    #[inline]
    pub fn emoji_texture(&self) -> &SparseEmojiTexture {
        &self.emoji_tex
    }

    /// Borrow the active `@group(1)` [`wgpu::BindGroup`] (zero storage buffers; identical on
    /// desktop and GLES 3.1).
    #[inline]
    pub fn bind_group(&self) -> &wgpu::BindGroup {
        &self.bind_group
    }

    /// Borrow the raw [`FieldAtlasResources`] views/buffers for consumers that construct their own
    /// `@group(1)` bind group against another [`FieldLayouts`] instance.
    #[inline]
    pub fn atlas_resources(&self) -> FieldAtlasResources<'_> {
        FieldAtlasResources {
            glyph_map: &self.glyphmap_view,
            curves: &self.curves_view,
            emoji_sheet: self.emoji_tex.view(),
            emoji_sampler: self.emoji_tex.sampler(),
            atlas_params: self.emoji_tex.params_buffer(),
        }
    }

    /// Create a `@group(1)` bind group over this atlas's live GPU views for `layouts`.
    pub fn create_bind_group_for(
        &self,
        device: &wgpu::Device,
        layouts: &FieldLayouts,
    ) -> wgpu::BindGroup {
        layouts.create_atlas_bind_group(
            device,
            "shared glyph atlas bg (g1)",
            &self.atlas_resources(),
        )
    }

    /// Monotonic generation incremented whenever any backing texture view is recreated and
    /// [`Self::bind_group`] is rebuilt (starts at `1`).
    #[inline]
    pub const fn generation(&self) -> u64 {
        self.generation
    }

    /// Total GPU memory in bytes owned by this atlas (`glyphmap` + `curves` + `SparseEmojiTexture`
    /// + 32 B `EmojiAtlasParams` uniform).
    #[inline]
    pub fn gpu_bytes(&self) -> u64 {
        let gm_bytes = u64::from(self.glyphmap_dims.0)
            * u64::from(self.glyphmap_dims.1)
            * u64::from(BYTES_PER_TEXEL);
        let cv_bytes = u64::from(self.curves_dims.0)
            * u64::from(self.curves_dims.1)
            * u64::from(BYTES_PER_TEXEL);
        let params_bytes = std::mem::size_of::<EmojiAtlasParams>() as u64;
        gm_bytes + cv_bytes + self.emoji_tex.gpu_bytes() + params_bytes
    }

    /// Colour-emoji cell bitmap dimensions `(cell_w, cell_h)` in texels, if an emoji source is
    /// attached.
    #[inline]
    pub fn emoji_cell_dims(&self) -> Option<(u32, u32)> {
        self.emoji_source.as_ref().map(|s| s.cell_dims())
    }

    /// Em-space horizontal advance recorded for `slot` (`0.0` for `BLANK_SLOT` / out-of-range).
    #[inline]
    pub fn slot_advance_em(&self, slot: Slot) -> f32 {
        self.font_atlas.slot_advance_em(slot)
    }

    /// Far-LOD alpha-weighted mean linear RGB + mean alpha (`[r, g, b, a]`) for a colour-emoji
    /// bitmap `slot`, or `None` for outline, sprite, and blank slots (matching `glyph-engine`'s
    /// `SegTintAccum` contract).
    #[inline]
    pub fn slot_ink(&self, slot: Slot) -> Option<[f32; 4]> {
        let sparse_idx = self.font_atlas.bitmap_cell(slot)?;
        self.emoji_source.as_ref()?.cell_ink(sparse_idx)
    }

    /// Materialize the dense per-slot `slot_ink` slice (`0..slot_count`) for `glyph-engine`'s
    /// `SegTintAccum::new`.
    pub fn slot_ink_table(&self) -> Vec<Option<[f32; 4]>> {
        slot_ink_table(&self.font_atlas, self.emoji_source.as_deref())
    }
}

fn merge_slot_ranges(a: Option<Range<u32>>, b: Option<Range<u32>>) -> Option<Range<u32>> {
    match (a, b) {
        (Some(x), Some(y)) => Some(x.start.min(y.start)..x.end.max(y.end)),
        (Some(x), None) => Some(x),
        (None, Some(y)) => Some(y),
        (None, None) => None,
    }
}

fn build_atlas_bind_group(
    device: &wgpu::Device,
    layouts: &FieldLayouts,
    glyphmap_view: &wgpu::TextureView,
    curves_view: &wgpu::TextureView,
    emoji_tex: &SparseEmojiTexture,
) -> wgpu::BindGroup {
    layouts.create_atlas_bind_group(
        device,
        "shared glyph atlas bg (g1)",
        &FieldAtlasResources {
            glyph_map: glyphmap_view,
            curves: curves_view,
            emoji_sheet: emoji_tex.view(),
            emoji_sampler: emoji_tex.sampler(),
            atlas_params: emoji_tex.params_buffer(),
        },
    )
}

fn create_uint_texture(
    device: &wgpu::Device,
    queue: &wgpu::Queue,
    label: &str,
    backing: TextureBacking<'_>,
) -> (wgpu::Texture, wgpu::TextureView, (u32, u32)) {
    let tex = device.create_texture(&wgpu::TextureDescriptor {
        label: Some(label),
        size: wgpu::Extent3d {
            width: backing.width,
            height: backing.height,
            depth_or_array_layers: 1,
        },
        mip_level_count: 1,
        sample_count: 1,
        dimension: wgpu::TextureDimension::D2,
        format: wgpu::TextureFormat::Rgba32Uint,
        usage: wgpu::TextureUsages::TEXTURE_BINDING | wgpu::TextureUsages::COPY_DST,
        view_formats: &[],
    });
    write_uint_rect(queue, &tex, backing, 0, 0, backing.width, backing.height);
    let view = tex.create_view(&wgpu::TextureViewDescriptor {
        label: Some(label),
        ..Default::default()
    });
    (tex, view, (backing.width, backing.height))
}

#[expect(
    clippy::too_many_arguments,
    reason = "uploads dirty rects or recreates texture/view in place for SharedGlyphAtlas::sync"
)]
fn sync_uint_texture(
    device: &wgpu::Device,
    queue: &wgpu::Queue,
    label: &str,
    dirty: &TextureDirty,
    backing: TextureBacking<'_>,
    tex: &mut wgpu::Texture,
    view: &mut wgpu::TextureView,
    dims: &mut (u32, u32),
) -> bool {
    if dirty.grew || dims.0 != backing.width || dims.1 != backing.height {
        let (new_tex, new_view, new_dims) = create_uint_texture(device, queue, label, backing);
        *tex = new_tex;
        *view = new_view;
        *dims = new_dims;
        true
    } else {
        for rect in dirty.rects() {
            write_uint_rect(queue, tex, backing, rect.x, rect.y, rect.width, rect.height);
        }
        false
    }
}

fn write_uint_rect(
    queue: &wgpu::Queue,
    tex: &wgpu::Texture,
    backing: TextureBacking<'_>,
    x: u32,
    y: u32,
    width: u32,
    height: u32,
) {
    // Dirty rects from `texel_range_to_rects` are either a single partial row (`height == 1`)
    // or full-width (`width == 1024`, `1024 * 16 = 16384` B which is 256-byte aligned), so each
    // rect maps to one contiguous slice of `backing.data`.
    let start = ((y * backing.width + x) * U32S_PER_TEXEL) as usize;
    let end = start + (width * height * U32S_PER_TEXEL) as usize;
    queue.write_texture(
        wgpu::TexelCopyTextureInfo {
            texture: tex,
            mip_level: 0,
            origin: wgpu::Origin3d { x, y, z: 0 },
            aspect: wgpu::TextureAspect::All,
        },
        bytemuck::cast_slice(&backing.data[start..end]),
        wgpu::TexelCopyBufferLayout {
            offset: 0,
            bytes_per_row: Some(width * BYTES_PER_TEXEL),
            rows_per_image: Some(height),
        },
        wgpu::Extent3d {
            width,
            height,
            depth_or_array_layers: 1,
        },
    );
}

#[cfg(test)]
mod tests {
    use std::future::Future;
    use std::pin::pin;
    use std::task::{Context, Poll, Waker};

    use glyph_field::{
        pack_glyphmap_texel, FieldLayouts, GLYPH_MODE_BITMAP, GLYPH_MODE_OUTLINE, GLYPH_MODE_SPRITE,
    };
    use glyph_font::{
        banded_advance_em, banded_curve_count, banded_mode, BandedSlugBuffer, EmojiSource, Face,
        FontChainBuilder,
    };

    use super::*;

    fn block_on<F: Future>(fut: F) -> F::Output {
        let mut cx = Context::from_waker(Waker::noop());
        let mut fut = pin!(fut);
        loop {
            match fut.as_mut().poll(&mut cx) {
                Poll::Ready(out) => return out,
                Poll::Pending => std::thread::yield_now(),
            }
        }
    }

    fn try_headless_device() -> Option<(wgpu::Device, wgpu::Queue)> {
        let instance = wgpu::Instance::default();
        let adapter = block_on(instance.request_adapter(&wgpu::RequestAdapterOptions {
            power_preference: wgpu::PowerPreference::LowPower,
            compatible_surface: None,
            force_fallback_adapter: false,
            ..Default::default()
        }))
        .ok()?;
        block_on(adapter.request_device(&wgpu::DeviceDescriptor {
            label: Some("shared_atlas test device"),
            required_features: wgpu::Features::empty(),
            required_limits: wgpu::Limits::downlevel_defaults().using_resolution(adapter.limits()),
            ..Default::default()
        }))
        .ok()
    }

    #[test]
    fn banded_slug_buffer_matches_glyph_field_pack_glyphmap_texel_bit_for_bit() {
        let fonts_dir = crate::repo_assets_dir().join("fonts");
        let emoji = Arc::new(SparseEmojiSource::open_default().expect("open emoji-sheet.bin"));
        let (mut atlas, fam) = FontChainBuilder::new()
            .fonts_dir(&fonts_dir)
            .primary_family("cousine")
            .emoji_source(Arc::clone(&emoji) as Arc<dyn EmojiSource>)
            .build()
            .expect("build cousine atlas");

        let a_slot = atlas.glyph(fam, Face::Regular, 'A');
        let sprite_slot = atlas.glyph(fam, Face::Regular, '░');
        let emoji_slot = atlas.glyph(fam, Face::Regular, '🚀');

        let mut banded = BandedSlugBuffer::new(2, 1);
        let _ = banded.sync_slots(&atlas, 0..atlas.slot_count());

        // Outline slot matches glyph_field::pack_glyphmap_texel bit-for-bit.
        let a_entry = banded.map_entry(a_slot);
        assert_eq!(
            a_entry,
            pack_glyphmap_texel(
                a_entry[0],
                banded_curve_count(a_entry),
                GLYPH_MODE_OUTLINE,
                atlas.slot_advance_em(a_slot),
                a_entry[3],
            )
        );
        assert_eq!(banded_mode(a_entry), GLYPH_MODE_OUTLINE);
        assert_eq!(
            banded_advance_em(a_entry).to_bits(),
            crate::text::fu_to_world(1229, 2320).to_bits()
        );

        // Sprite slot matches glyph_field::pack_glyphmap_texel bit-for-bit.
        let sp_entry = banded.map_entry(sprite_slot);
        assert_eq!(
            sp_entry,
            pack_glyphmap_texel(
                sp_entry[0],
                banded_curve_count(sp_entry),
                GLYPH_MODE_SPRITE,
                atlas.slot_advance_em(sprite_slot),
                atlas.map_entry(sprite_slot)[3],
            )
        );
        assert_eq!(banded_mode(sp_entry), GLYPH_MODE_SPRITE);

        // Bitmap emoji slot matches glyph_field::pack_glyphmap_texel bit-for-bit with sparse idx 0.
        let em_entry = banded.map_entry(emoji_slot);
        assert_eq!(
            em_entry,
            pack_glyphmap_texel(
                0,
                0,
                GLYPH_MODE_BITMAP,
                atlas.slot_advance_em(emoji_slot),
                0, // first sparse emoji allocated = sparse_idx 0
            )
        );
        assert_eq!(banded_mode(em_entry), GLYPH_MODE_BITMAP);
        assert_eq!(
            banded_advance_em(em_entry).to_bits(),
            crate::text::fu_to_world(2458, 2320).to_bits()
        );
    }

    #[test]
    fn shared_glyph_atlas_sync_generation_and_sparse_vram_budget() {
        let Some((device, queue)) = try_headless_device() else {
            eprintln!("skipping GPU SharedGlyphAtlas test: no headless wgpu adapter available");
            return;
        };
        let layouts = FieldLayouts::new(&device, "test ", &[]);
        let fonts_dir = crate::repo_assets_dir().join("fonts");
        let emoji = Arc::new(SparseEmojiSource::open_default().expect("open emoji-sheet.bin"));
        let (atlas, fam) = FontChainBuilder::new()
            .fonts_dir(&fonts_dir)
            .primary_family("cousine")
            .emoji_source(Arc::clone(&emoji) as Arc<dyn EmojiSource>)
            .build()
            .expect("build cousine atlas");

        let mut shared = SharedGlyphAtlas::new(&device, &queue, &layouts, atlas, Some(emoji));
        assert_eq!(shared.generation(), 1);
        assert_eq!(shared.emoji_cell_dims(), Some((136, 128)));
        // At boot: 4 curve rows (64 KiB) + 2 map rows (32 KiB) + 4 B placeholder + 32 B uniform
        // — well under 256 KiB (vs ~361 MiB legacy eager emoji sheet!).
        let boot_bytes = shared.gpu_bytes();
        assert!(
            boot_bytes < 256 * 1024,
            "boot SharedGlyphAtlas VRAM should be <256 KiB, got {boot_bytes} B"
        );

        // Clean sync is a no-op (no rebind, no generation bump).
        assert!(!shared.sync(&device, &queue, &layouts));
        assert_eq!(shared.generation(), 1);

        // Allocate a few ASCII glyphs (fits inside initial 4 curve rows / 2 map rows):
        // sync uploads dirty rects WITHOUT rebuilding @group(1) or bumping generation.
        let a_slot = shared.font_atlas_mut().glyph(fam, Face::Regular, 'A');
        assert!(!shared.sync(&device, &queue, &layouts));
        assert_eq!(shared.generation(), 1);
        assert!(shared.slot_advance_em(a_slot) > 0.5);
        assert!(shared.slot_ink(a_slot).is_none());

        // Allocate a colour emoji: SparseEmojiTexture grows from 1×1×1 placeholder -> 8×2×1,
        // which MUST rebuild @group(1) and bump generation to 2, while staying < 2 MiB VRAM.
        let fire_slot = shared.font_atlas_mut().glyph(fam, Face::Regular, '🔥');
        assert!(shared.sync(&device, &queue, &layouts));
        assert_eq!(shared.generation(), 2);
        assert!(shared.slot_ink(fire_slot).is_some());
        let after_emoji_bytes = shared.gpu_bytes();
        assert!(
            after_emoji_bytes > boot_bytes && after_emoji_bytes < 4 * 1024 * 1024,
            "sparse 1-emoji VRAM should be ~1.5 MiB (<4 MiB), got {after_emoji_bytes} B"
        );

        // Subsequent clean sync stays O(1) no-op.
        assert!(!shared.sync(&device, &queue, &layouts));
        assert_eq!(shared.generation(), 2);

        // Second emoji fits in existing 8×2×1 layer (16 cells): uploads cell WITHOUT rebind.
        let rocket_slot = shared.font_atlas_mut().glyph(fam, Face::Regular, '🚀');
        assert!(!shared.sync(&device, &queue, &layouts));
        assert_eq!(shared.generation(), 2);
        assert!(shared.slot_ink(rocket_slot).is_some());
        let inks = shared.slot_ink_table();
        assert!(inks[fire_slot as usize].is_some());
        assert!(inks[rocket_slot as usize].is_some());
        assert!(inks[a_slot as usize].is_none());
    }
}
