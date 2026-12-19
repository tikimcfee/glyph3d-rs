//! The [`GlyphField`] trait: everything a scene or terminal host does to the
//! per-glyph storage, phrased without its slot format; and [`GlyphFieldGpu`],
//! its draw on a wgpu device.

use std::cell::{Ref, RefMut};
use std::ops::Range;

use crate::{GlyphFieldMode, GlyphPlacement, HostSlots, ItemParamsGpu};
#[cfg(feature = "wgpu")]
use crate::{PipeMode, SyncStats};

/// A built glyph field: per-glyph slot storage in host blocks, and the verbs
/// that edit single glyphs or contiguous ranges.
///
/// Slots are addressed by a global index `0..glyph_count()`. Storage is split
/// into chunks of `chunk_capacity()` slots (the host blocks; a repo-scale
/// field exceeds one storage binding), so a draw names `(chunk, chunk-local
/// range)` and slot `s` lives at `(s / chunk_capacity, s % chunk_capacity)`.
/// A mode never reorders slots — culling, picking and styling all key on the
/// slot index.
pub trait GlyphField {
    /// Which implementation this is.
    fn mode(&self) -> GlyphFieldMode;

    /// Total live glyph slots.
    fn glyph_count(&self) -> u32;

    /// Slots per chunk (uniform; the last chunk may hold fewer).
    fn chunk_capacity(&self) -> u32;

    /// Bytes of slot storage per glyph (the mode's record size; diagnostics
    /// and upload accounting).
    fn slot_bytes(&self) -> u32;

    /// Live slots in each chunk, in chunk order.
    fn chunk_glyph_counts(&self) -> &[u32];

    /// Number of chunks.
    fn chunk_count(&self) -> u32 {
        self.chunk_glyph_counts().len() as u32
    }

    // ── single-glyph verbs ─────────────────────────────────────────────

    /// Set one glyph's foreground color (packed RGBA8, sRGB display values).
    fn write_color(&self, slot: u32, rgba: u32);

    /// Move one glyph (glyph-local position; the group TRS applies on top).
    fn write_position(&self, slot: u32, position: [f32; 3]);

    /// Resize one glyph's cell.
    fn write_extent(&self, slot: u32, advance: f32, height: f32);

    /// Change the group ID for one glyph. `item` is the glyph's item index.
    fn write_group_id(&self, slot: u32, item: u32, group_id: u32);

    // ── bulk verbs ─────────────────────────────────────────────────────

    /// Rewrite the full placement of the contiguous slots
    /// `first_slot .. first_slot + placements.len()`.
    fn write_placements(&self, first_slot: u32, placements: &[GlyphPlacement]);

    /// Set the colors of the contiguous slots starting at `first_slot`
    /// (clamped to the field).
    fn write_colors(&self, first_slot: u32, colors: &[u32]);

    // ── what a renderer draws from ─────────────────────────────────────

    /// The slots on the host, in blocks that are this field's chunks.
    fn host_slots(&self) -> Ref<'_, HostSlots>;

    /// Mutable borrow of the host blocks (used by GPU sync to mark uploaded
    /// dirty sub-ranges clean).
    fn host_slots_mut(&self) -> RefMut<'_, HostSlots>;

    /// Release CPU host memory for every clean block already synced to the GPU,
    /// returning the number of host bytes freed.
    fn release_clean_host_blocks(&self) -> usize {
        self.host_slots_mut().release_clean_blocks()
    }

    /// The item table the mode's shader reads (one row per item; Derived).
    fn item_table(&self) -> &[ItemParamsGpu];

    /// Monotonic version of `item_table`, bumped whenever an item row changes.
    fn item_table_version(&self) -> u64 {
        0
    }

    /// The group overrides table as the shader reads it (index 0 unused), and
    /// its monotonic version.
    fn group_overrides(&self) -> Ref<'_, [u32]>;
    fn group_overrides_version(&self) -> u64;

    /// Number of active prefix entries in `group_overrides` (at least 1 for
    /// unused index 0; lets GPU sync upload only the active prefix).
    fn group_overrides_used_len(&self) -> usize {
        self.group_overrides().len()
    }
}

/// A field's draw on a wgpu device: the device copy of its slots and tables,
/// its `@group(2)` chunk bind groups, and draw recording.
///
/// The caller binds `@group(0)` (frame/scene) and `@group(1)` (shared atlas)
/// once per pass, then invokes [`Self::record_draws`] (desktop) or
/// [`Self::record_draws_gles`] (GLES 3.1 downlevel).
#[cfg(feature = "wgpu")]
pub trait GlyphFieldGpu {
    /// Bring the device copy up to `field`'s host state: upload only dirty
    /// slot sub-ranges, grow/reallocate chunk or item buffers as needed, and
    /// upload dirty group overrides.
    fn sync(
        &mut self,
        device: &wgpu::Device,
        queue: &wgpu::Queue,
        field: &dyn GlyphField,
    ) -> SyncStats;

    /// The standalone normal glyph pipeline, if this GPU object owns pipelines
    /// (returns `None` for lightweight Stage fields sharing a central pipeline cache).
    fn glyph_pipeline(&self) -> Option<&wgpu::RenderPipeline>;

    /// Build a pipeline over this field's shader and layout for `pipe_mode` and
    /// target formats (`PipeMode::Mask` for selection masks / `R8Unorm` bake).
    fn create_pipeline(
        &mut self,
        device: &wgpu::Device,
        color_format: wgpu::TextureFormat,
        depth_format: Option<wgpu::TextureFormat>,
        sample_count: u32,
        pipe_mode: PipeMode,
        cache: Option<&wgpu::PipelineCache>,
    ) -> Option<wgpu::RenderPipeline>;

    /// Record desktop draws for `(chunk, chunk-local slot range)` pairs.
    /// Caller has already set pipeline, `@group(0)`, and `@group(1)`.
    /// Sets index buffer and binds `@group(2)` only when `chunk` changes.
    fn record_draws(&self, pass: &mut wgpu::RenderPass<'_>, draws: &[(u32, Range<u32>)]);

    /// Record GLES 3.1 downlevel draws (`VertexStepMode::Instance`, slot 0).
    /// Caller has already set the GLES pipeline, `@group(0)` (with dynamic offset),
    /// and `@group(1)`.
    fn record_draws_gles(&self, pass: &mut wgpu::RenderPass<'_>, draws: &[(u32, Range<u32>)]);

    /// Read back `out.len()` raw 32-bit words of the device copy starting at
    /// `slot`'s first byte, waiting at most `wait_limit`.
    fn read_slot_words(
        &self,
        device: &wgpu::Device,
        queue: &wgpu::Queue,
        slot: u32,
        out: &mut [u32],
        wait_limit: std::time::Duration,
    );
}

/// Split the global slot run `first_slot .. first_slot + count` into
/// per-chunk pieces: `(chunk, chunk-local slot range, offset of the piece
/// within the run)`. Pieces come out in ascending slot order, one per chunk
/// the run touches.
pub fn split_at_chunks(
    first_slot: u32,
    count: u32,
    chunk_capacity: u32,
) -> impl Iterator<Item = (u32, Range<u32>, u32)> {
    let end = first_slot + count;
    let mut cursor = first_slot;
    std::iter::from_fn(move || {
        if cursor >= end {
            return None;
        }
        let chunk = cursor / chunk_capacity;
        let chunk_start = chunk * chunk_capacity;
        let piece_end = end.min(chunk_start + chunk_capacity);
        let piece = (
            chunk,
            (cursor - chunk_start)..(piece_end - chunk_start),
            cursor - first_slot,
        );
        cursor = piece_end;
        Some(piece)
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn split_inside_one_chunk() {
        let pieces: Vec<_> = split_at_chunks(5, 3, 10).collect();
        assert_eq!(pieces, [(0, 5..8, 0)]);
    }

    #[test]
    fn split_straddles_chunks() {
        let pieces: Vec<_> = split_at_chunks(8, 15, 10).collect();
        assert_eq!(pieces, [(0, 8..10, 0), (1, 0..10, 2), (2, 0..3, 12)]);
    }

    #[test]
    fn split_empty_run() {
        assert_eq!(split_at_chunks(4, 0, 10).count(), 0);
    }
}
