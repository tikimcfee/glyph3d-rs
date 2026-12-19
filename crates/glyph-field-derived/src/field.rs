//! [`DerivedField`]: the unified [`GlyphField`] implementation over 20 B
//! [`DerivedSlot`]s on the host; [`crate::field_gpu::DerivedFieldGpu`] syncs
//! dirty sub-ranges and draws it on wgpu.

use std::cell::{Cell, Ref, RefCell, RefMut};
use std::collections::HashMap;

use glyph_field::{
    GlyphField, GlyphFieldMode, GlyphPlacement, HostSlots, ItemParamsGpu, SlotSource,
};

use crate::derive::{item_lane, override_lane, OVERRIDE_MAX};
use crate::slot::{DerivedSlot, COLOR_OFFSET, ITEM_AND_GROUP_OFFSET, SLOT_BYTES, X_OFFSET};
use crate::upload::DerivedTranscode;

const _: () = assert!(
    ITEM_AND_GROUP_OFFSET == COLOR_OFFSET + 4,
    "write_placements writes colour and group as one 8 B run"
);
const SLOT_WORDS: usize = (SLOT_BYTES / 4) as usize;

/// The unified Derived glyph field: compact 20 B slots per glyph serving repos,
/// libraries, agent cards, live terminals, and UI text.
///
/// Supports zero-allocation single/bulk slot writes, dynamic resizing with
/// amortized host/device capacity, mutable `item_table` rows (e.g. moving a
/// terminal's `origin_x`/`origin_y` without dirtying any slots), and
/// deduplicated `group_overrides`.
pub struct DerivedField {
    slots: RefCell<HostSlots>,
    /// Live slots per chunk, kept in sync by [`Self::resize`].
    chunk_counts: Vec<u32>,
    /// The item table, one row per item (at least one default row).
    item_table: Vec<ItemParamsGpu>,
    /// Monotonic counter bumped whenever `item_table` mutates.
    item_table_version: u64,
    /// Mirror of `item_table[i].group` for fast override elision.
    item_groups: Vec<u32>,
    /// Resident group overrides (`@group(2) @binding(2)`): index 0 unused,
    /// indices `1..next_override` active.
    group_overrides: RefCell<Vec<u32>>,
    /// Deduplication map (`group_id -> override_idx` in `1..=OVERRIDE_MAX`) so
    /// repeated assignments of the same override group never leak override slots.
    override_by_group: RefCell<HashMap<u32, u32>>,
    overrides_version: Cell<u64>,
    next_override: Cell<u32>,
}

impl DerivedField {
    /// Build a field over `source`: host blocks emitted by `HyperLayout` Pass 2,
    /// or neutral 48 B `GlyphInstance` slices transcoded into blocks of `block_slots`.
    pub fn new(
        source: SlotSource<'_>,
        item_params: &[ItemParamsGpu],
        item_of_group: &[u32],
        block_slots: usize,
    ) -> Self {
        let default_items = [ItemParamsGpu::default()];
        let item_table = if item_params.is_empty() {
            &default_items[..]
        } else {
            item_params
        };
        let transcode = DerivedTranscode {
            item_params: item_table,
            item_of_group,
            no_items: item_params.is_empty(),
        };
        let slots = match source {
            SlotSource::Blocks(slots) => slots,
            SlotSource::Host {
                slices,
                glyph_count,
            } => glyph_field::transcode_host_slots(&slices, glyph_count, block_slots, &transcode),
        };
        Self::from_host_slots(slots, item_table)
    }

    /// Construct an empty dynamic field (e.g. for a live terminal or `UiText` layer)
    /// that can grow via [`Self::resize`] and accept [`Self::write_slots_slice`].
    pub fn new_empty(block_slots: usize, item_params: &[ItemParamsGpu]) -> Self {
        Self::new_empty_with_capacity(1, block_slots, item_params)
    }

    /// Construct an empty dynamic field with preallocated slot capacity in block 0
    /// so initial fills up to `initial_cap` avoid reallocations.
    pub fn new_empty_with_capacity(
        initial_cap: usize,
        block_slots: usize,
        item_params: &[ItemParamsGpu],
    ) -> Self {
        let default_items = [ItemParamsGpu::default()];
        let items = if item_params.is_empty() {
            &default_items[..]
        } else {
            item_params
        };
        let slots = HostSlots::empty_with_capacity(initial_cap, block_slots, SLOT_WORDS);
        Self::from_host_slots(slots, items)
    }

    fn from_host_slots(slots: HostSlots, item_table: &[ItemParamsGpu]) -> Self {
        let chunk_counts = (0..slots.blocks().len())
            .map(|k| slots.block_len(k) as u32)
            .collect();
        Self {
            slots: RefCell::new(slots),
            chunk_counts,
            item_groups: item_table.iter().map(|p| p.group).collect(),
            item_table: item_table.to_vec(),
            item_table_version: 0,
            group_overrides: RefCell::new(vec![0u32]),
            override_by_group: RefCell::new(HashMap::new()),
            overrides_version: Cell::new(0),
            next_override: Cell::new(1),
        }
    }

    /// Resize the live slot count dynamically (e.g. terminal grid resize or
    /// `UiText` frame change), preserving existing slots in `0..min(old, new)`
    /// and zeroing newly exposed slots.
    pub fn resize(&mut self, new_len: usize) {
        let slots = self.slots.get_mut();
        slots.resize(new_len);
        self.chunk_counts.clear();
        self.chunk_counts
            .extend((0..slots.blocks().len()).map(|k| slots.block_len(k) as u32));
    }

    /// Zero-allocation write of one complete 20 B [`DerivedSlot`].
    pub fn write_slot(&self, slot: u32, value: DerivedSlot) {
        let words: &[u32] = bytemuck::cast_slice(std::slice::from_ref(&value));
        self.slots.borrow_mut().write(slot, 0, words);
    }

    /// Zero-allocation bulk write of contiguous [`DerivedSlot`]s (1 `RefCell`
    /// borrow + 1 `Arc::make_mut` + 1 memcpy per touched block).
    pub fn write_slots_slice(&self, first_slot: u32, values: &[DerivedSlot]) {
        if values.is_empty() {
            return;
        }
        let words: &[u32] = bytemuck::cast_slice(values);
        self.slots.borrow_mut().write_slice(first_slot, words);
    }

    /// Blank (`DerivedSlot::blank()`) contiguous slots `first_slot..first_slot + count`.
    pub fn clear_slots_range(&self, first_slot: u32, count: usize) {
        self.slots.borrow_mut().clear_range(first_slot, count);
    }

    /// Update a single row of `item_table` (growing the table with defaults if
    /// `idx >= len`). Never dirties any `DerivedSlot`s — toggling a terminal's
    /// fullscreen/titlebar `origin_x`/`origin_y` uploads only this 80 B row.
    pub fn set_item(&mut self, idx: usize, item: ItemParamsGpu) {
        if idx >= self.item_table.len() {
            self.item_table.resize(idx + 1, ItemParamsGpu::default());
            self.item_groups.resize(idx + 1, 0);
        }
        if self.item_table[idx] != item {
            self.item_table[idx] = item;
            self.item_groups[idx] = item.group;
            self.item_table_version += 1;
        }
    }

    /// Replace the entire `item_table` (keeping at least one default row if empty).
    pub fn set_items(&mut self, items: &[ItemParamsGpu]) {
        let default_items = [ItemParamsGpu::default()];
        let next = if items.is_empty() {
            &default_items[..]
        } else {
            items
        };
        if self.item_table.as_slice() != next {
            self.item_table.clear();
            self.item_table.extend_from_slice(next);
            self.item_groups.clear();
            self.item_groups.extend(next.iter().map(|p| p.group));
            self.item_table_version += 1;
        }
    }

    /// Number of unique override groups currently allocated (for diagnostics/tests).
    pub fn active_override_count(&self) -> u32 {
        self.next_override.get() - 1
    }

    /// Release CPU host backing for every clean block already synced to the GPU,
    /// returning the number of host bytes freed.
    ///
    /// Preserves `glyph_count()`, `chunk_glyph_counts()`, and per-block
    /// capacities. Subsequent sparse edits (`write_color`, `write_colors`,
    /// `write_position`, `write_group_id`, `write_slots_slice`, `clear_slots_range`)
    /// queue word-level patches applied directly to the GPU chunk buffers on the
    /// next sync without clobbering untouched words.
    pub fn release_clean_host_blocks(&mut self) -> usize {
        self.slots.get_mut().release_clean_blocks()
    }

    /// Zero-allocation write of whole `u32` words at `word_offset` inside `slot`.
    #[inline]
    fn write_words(&self, slot: u32, word_offset: usize, words: &[u32]) {
        self.slots.borrow_mut().write(slot, word_offset, words);
    }
}

impl GlyphField for DerivedField {
    fn mode(&self) -> GlyphFieldMode {
        GlyphFieldMode::Derived
    }

    fn glyph_count(&self) -> u32 {
        self.slots.borrow().len() as u32
    }

    fn chunk_capacity(&self) -> u32 {
        self.slots.borrow().block_slots() as u32
    }

    fn slot_bytes(&self) -> u32 {
        SLOT_BYTES as u32
    }

    fn chunk_glyph_counts(&self) -> &[u32] {
        &self.chunk_counts
    }

    fn write_color(&self, slot: u32, rgba: u32) {
        self.write_words(slot, (COLOR_OFFSET / 4) as usize, &[rgba]);
    }

    fn write_position(&self, slot: u32, position: [f32; 3]) {
        self.write_words(slot, (X_OFFSET / 4) as usize, &[position[0].to_bits()]);
    }

    fn write_extent(&self, _slot: u32, _advance: f32, _height: f32) {
        // Derived mode reads advance from glyphmap.z (or cell_w * span_cols) and height from ItemParamsGpu.
    }

    /// Keeps the glyph's item lane intact and assigns a deduplicated override
    /// index whenever `group_id != item_table[item].group`.
    fn write_group_id(&self, slot: u32, item: u32, group_id: u32) {
        let own = self.item_groups.get(item as usize).copied().unwrap_or(item);
        let lane = if group_id == own {
            item_lane(item)
        } else {
            let existing = self.override_by_group.borrow().get(&group_id).copied();
            let idx = if let Some(idx) = existing {
                idx
            } else {
                let idx = self.next_override.get();
                if idx > OVERRIDE_MAX {
                    log::warn!(
                        "derived field: out of group overrides ({OVERRIDE_MAX} unique groups in use); glyph keeps its group"
                    );
                    return;
                }
                self.next_override.set(idx + 1);
                self.override_by_group.borrow_mut().insert(group_id, idx);
                let mut overrides = self.group_overrides.borrow_mut();
                if overrides.len() <= idx as usize {
                    overrides.resize(idx as usize + 1, 0);
                }
                overrides[idx as usize] = group_id;
                self.overrides_version.set(self.overrides_version.get() + 1);
                idx
            };
            override_lane(item, idx)
        };
        self.write_words(slot, (ITEM_AND_GROUP_OFFSET / 4) as usize, &[lane]);
    }

    fn write_placements(&self, first_slot: u32, placements: &[GlyphPlacement]) {
        if placements.is_empty() {
            return;
        }
        let mut slots = self.slots.borrow_mut();
        for (i, p) in placements.iter().enumerate() {
            let slot = first_slot + i as u32;
            slots.write(slot, (X_OFFSET / 4) as usize, &[p.position[0].to_bits()]);
            // w3 colour and w4 item_and_group are adjacent (pinned above).
            slots.write(
                slot,
                (COLOR_OFFSET / 4) as usize,
                &[p.color, item_lane(p.item)],
            );
        }
    }

    fn write_colors(&self, first_slot: u32, colors: &[u32]) {
        self.slots
            .borrow_mut()
            .write_field_slice(first_slot, (COLOR_OFFSET / 4) as usize, colors);
    }

    fn host_slots(&self) -> Ref<'_, HostSlots> {
        self.slots.borrow()
    }

    fn host_slots_mut(&self) -> RefMut<'_, HostSlots> {
        self.slots.borrow_mut()
    }

    fn item_table(&self) -> &[ItemParamsGpu] {
        &self.item_table
    }

    fn item_table_version(&self) -> u64 {
        self.item_table_version
    }

    fn group_overrides(&self) -> Ref<'_, [u32]> {
        Ref::map(self.group_overrides.borrow(), Vec::as_slice)
    }

    fn group_overrides_version(&self) -> u64 {
        self.overrides_version.get()
    }

    fn group_overrides_used_len(&self) -> usize {
        self.next_override.get() as usize
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use glyph_field::BlockUploadPlan;

    #[test]
    fn group_overrides_deduplicates_10000_repeated_writes() {
        let items = [ItemParamsGpu::default()];
        let mut field = DerivedField::new_empty_with_capacity(64, 1024, &items);
        field.resize(16);

        // 10,000 repeated writes cycling across 5 distinct override groups must
        // allocate only 5 override slots and never hit OVERRIDE_MAX (4095).
        for step in 0..10_000u32 {
            let slot = step % 16;
            let group_id = 100 + (step % 5);
            field.write_group_id(slot, 0, group_id);
        }
        assert_eq!(field.active_override_count(), 5);
        assert_eq!(field.group_overrides_used_len(), 6);
        assert_eq!(field.group_overrides_version(), 5);

        // Setting back to item's own group (0) clears the override lane.
        field.write_group_id(0, 0, 0);
        let words = field.host_slots().slot(0).to_vec();
        assert_eq!(words[4], item_lane(0));
    }

    #[test]
    fn dynamic_terminal_workflow_dirty_row_and_mutable_item_table() {
        let term_item = ItemParamsGpu::terminal(0, 10.0, -20.0, 0.0, 9.0, 18.0, 15.0, 1.5);
        let mut field = DerivedField::new_empty_with_capacity(4096, 262_144, &[term_item]);
        let cols = 120usize;
        let rows = 30usize;
        field.resize(cols * rows);
        assert_eq!(field.glyph_count(), (cols * rows) as u32);
        assert_eq!(field.chunk_glyph_counts(), &[(cols * rows) as u32]);

        // Pretend initial sync completed.
        let cap = field.host_slots().block_cap(0);
        let ver0 = field.host_slots().version(0);
        field.host_slots_mut().mark_clean(0, ver0);

        // Moving the terminal's origin_x/origin_y mutates only item_table, ZERO slot dirtiness!
        let moved = ItemParamsGpu::terminal(0, 0.0, 0.0, 0.0, 9.0, 18.0, 15.0, 1.5);
        field.set_item(0, moved);
        assert_eq!(field.item_table_version(), 1);
        assert_eq!(
            field.host_slots().plan_upload(0, ver0, cap),
            BlockUploadPlan::UpToDate,
            "moving origin_x/origin_y must not dirty any DerivedSlots"
        );

        // Write one dirty row (row 5: 120 slots via write_slots_slice).
        let row_slots: Vec<DerivedSlot> = (0..cols)
            .map(|c| {
                DerivedSlot::cell((c as f32) * 9.0, 5, 65 + (c as u32 % 26), 1, 0xFFFF_FFFF, 0)
            })
            .collect();
        field.write_slots_slice((5 * cols) as u32, &row_slots);
        assert_eq!(
            field.host_slots().plan_upload(0, ver0, cap),
            BlockUploadPlan::SubRange {
                slots: (5 * cols)..(6 * cols)
            }
        );

        // Idempotent set_item does not bump item_table_version.
        field.set_item(0, moved);
        assert_eq!(field.item_table_version(), 1);

        // Growing item_table via set_item(3, ...) expands cleanly.
        let ui_item = ItemParamsGpu::ui_text(2, 4.0, -8.0, 0.1, 14.0);
        field.set_item(3, ui_item);
        assert_eq!(field.item_table().len(), 4);
        assert_eq!(field.item_table()[3], ui_item);
        assert_eq!(field.item_table_version(), 2);
    }

    #[test]
    fn multichunk_writes_and_placements_preserve_row_and_glyph_id() {
        let mut field = DerivedField::new_empty(4, &[ItemParamsGpu::default()]);
        field.resize(10);
        assert_eq!(field.chunk_glyph_counts(), &[4, 4, 2]);

        let batch: Vec<DerivedSlot> = (0..6u32)
            .map(|i| DerivedSlot::new(i as f32, 10 + i, 70_000 + i, 3, 0xFF00_0001 + i, 0))
            .collect();
        // Straddles chunk 0 (slots 2..4) and chunk 1 (slots 4..8).
        field.write_slots_slice(2, &batch);

        // write_placements must update X, color, and item lane while preserving row & glyph_and_wrap.
        let p = GlyphPlacement {
            position: [99.5, -1.0, -2.0],
            glyph_id: 0,
            color: 0xAABB_CCDD,
            group_id: 0,
            item: 0,
            advance: 0.6,
            height: 1.0,
        };
        field.write_placements(4, &[p]);
        let words = field.host_slots().slot(4).to_vec();
        let slot: DerivedSlot = *bytemuck::from_bytes(bytemuck::cast_slice(&words));
        assert_eq!(slot.x, 99.5);
        assert_eq!(slot.color, 0xAABB_CCDD);
        assert_eq!(slot.row, 12, "write_placements must preserve row");
        assert_eq!(
            slot.glyph_id(),
            70_002,
            "write_placements must preserve glyph_id"
        );
        assert_eq!(
            slot.wrap_segment(),
            3,
            "write_placements must preserve wrap_segment"
        );

        // Bulk write_colors straddling chunks 0 and 1.
        field.write_colors(3, &[0x1111_1111, 0x2222_2222, 0x3333_3333]);
        assert_eq!(field.host_slots().slot(3)[3], 0x1111_1111);
        assert_eq!(field.host_slots().slot(4)[3], 0x2222_2222);
        assert_eq!(field.host_slots().slot(5)[3], 0x3333_3333);

        // clear_slots_range zeroes slots across chunks.
        field.clear_slots_range(3, 3);
        assert_eq!(field.host_slots().slot(3), [0; 5]);
        assert_eq!(field.host_slots().slot(4), [0; 5]);
        assert_eq!(field.host_slots().slot(5), [0; 5]);

        // Resize to 0 and back preserves clean empty invariant.
        field.resize(0);
        assert_eq!(field.glyph_count(), 0);
        assert_eq!(field.chunk_glyph_counts(), &[1]);
        field.resize(5);
        assert_eq!(field.glyph_count(), 5);
        assert_eq!(field.chunk_glyph_counts(), &[4, 1]);
    }

    #[test]
    fn group_overrides_starts_minimal_and_grows_lazily() {
        let field = DerivedField::new_empty_with_capacity(8, 64, &[ItemParamsGpu::default()]);
        assert_eq!(
            field.group_overrides().len(),
            1,
            "fresh field holds only the 4 B unused index-0 sentinel"
        );
        assert_eq!(field.group_overrides_used_len(), 1);
        assert_eq!(field.active_override_count(), 0);

        field.write_group_id(0, 0, 77);
        assert_eq!(field.group_overrides().len(), 2);
        assert_eq!(field.group_overrides()[1], 77);
        assert_eq!(field.group_overrides_used_len(), 2);
        assert_eq!(field.active_override_count(), 1);
    }

    #[test]
    fn release_clean_host_blocks_frees_host_ram_and_accepts_sparse_edits() {
        let mut field = DerivedField::new_empty(4, &[ItemParamsGpu::default()]);
        field.resize(6);
        field.write_slot(0, DerivedSlot::new(1.5, 2, 65, 0, 0xFF11_2233, 0));

        // Before mark_clean, nothing is released.
        assert_eq!(field.release_clean_host_blocks(), 0);

        // Mark both blocks clean (as DerivedFieldGpu does after GPU upload).
        let (v0, v1) = {
            let mut slots = field.host_slots_mut();
            let v0 = slots.version(0);
            let v1 = slots.version(1);
            slots.mark_clean(0, v0);
            slots.mark_clean(1, v1);
            (v0, v1)
        };
        let freed = field.release_clean_host_blocks();
        assert_eq!(freed, (4 + 2) * 20);
        assert_eq!(field.glyph_count(), 6);
        assert_eq!(field.chunk_glyph_counts(), &[4, 2]);
        assert_eq!(field.host_slots().resident_bytes(), 0);

        // Sparse post-release color write queues a ReleasedPatch cleanly.
        field.write_color(0, 0xFFAA_BBCC);
        assert_eq!(
            field.host_slots().plan_upload(0, v0, 4),
            BlockUploadPlan::ReleasedPatches
        );
        assert_eq!(
            field.host_slots().plan_upload(1, v1, 2),
            BlockUploadPlan::UpToDate
        );
    }
}
