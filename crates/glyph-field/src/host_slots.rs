//! A field's slots resident on the host, in blocks.
//!
//! Each block is an `Arc<[u32]>` of `cap * slot_words` words (`cap <= block_slots`)
//! holding `len <= cap` live slots. Blocks correspond 1:1 to GPU storage chunks:
//! block `k` holds slots `k * block_slots ..`, the same slot math culling and
//! picking key on (`chunk_capacity`).
//!
//! Every write is copy-on-write per block (`Arc::make_mut`), bumps the block's
//! monotonic `version`, and coalesces into `[dirty_lo, dirty_hi)`. When synced
//! through [`HostSlots::plan_upload`] + [`HostSlots::mark_clean`], only the
//! dirty sub-range is uploaded (e.g. 2.4 KiB for a single 120-col terminal row
//! instead of a 5.24 MiB full block). If a second consumer missed an earlier
//! clean, `dirty_base != uploaded_version` safely falls back to a full block upload.
//!
//! [`HostSlots::resize`] grows or shrinks live slot counts dynamically with
//! amortized 2× capacity on the active trailing block so live terminals and
//! `UiText` layers avoid per-frame reallocations.

use std::ops::Range;
use std::sync::Arc;

/// What a GPU sync needs to do for one block of [`HostSlots`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum BlockUploadPlan {
    /// Device copy is already at the block's current version and capacity.
    UpToDate,
    /// Block capacity changed (or is a brand-new chunk): allocate a buffer of
    /// `cap_slots` slots and upload `0..live_slots`.
    Reallocate { cap_slots: usize, live_slots: usize },
    /// Buffer capacity is unchanged: upload only `slots` (`lo..hi`) in place.
    SubRange { slots: Range<usize> },
}

#[derive(Clone, Debug)]
struct BlockState {
    /// Monotonic counter bumped by every write or capacity change.
    version: u64,
    /// Block version as of the last [`HostSlots::mark_clean`]. When a consumer's
    /// `uploaded_version == dirty_base`, `[dirty_lo, dirty_hi)` covers every write
    /// since its last upload.
    dirty_base: u64,
    dirty_lo: usize,
    dirty_hi: usize,
    /// Live slots stored in this block (`>= 1` on block 0 so empty fields still
    /// bind one zeroed slot; `<= cap`).
    len: usize,
    /// Allocated slot capacity of `blocks[k]` (`blocks[k].len() == cap * slot_words`).
    cap: usize,
}

impl BlockState {
    fn new(len: usize, cap: usize) -> Self {
        Self {
            version: 0,
            dirty_base: 0,
            dirty_lo: usize::MAX,
            dirty_hi: 0,
            len,
            cap,
        }
    }

    fn mark_dirty(&mut self, lo: usize, hi: usize) {
        if lo < hi {
            self.dirty_lo = self.dirty_lo.min(lo);
            self.dirty_hi = self.dirty_hi.max(hi);
        }
        self.version += 1;
    }

    fn mark_clean(&mut self, version: u64) {
        if self.version == version {
            self.dirty_base = version;
            self.dirty_lo = usize::MAX;
            self.dirty_hi = 0;
        }
    }
}

fn alloc_zeroed_block(cap_slots: usize, slot_words: usize) -> Arc<[u32]> {
    // SAFETY: zero is a valid u32 bit pattern, so a zeroed slice is initialized.
    unsafe { Arc::<[u32]>::new_zeroed_slice(cap_slots * slot_words).assume_init() }
}

/// The slots, `slot_words` words each, in blocks of up to `block_slots` slots
/// (an empty field still stores one zeroed slot in block 0 so device bindings
/// are always non-empty).
#[derive(Clone, Debug)]
pub struct HostSlots {
    blocks: Vec<Arc<[u32]>>,
    states: Vec<BlockState>,
    block_slots: usize,
    slot_words: usize,
    len: usize,
}

impl HostSlots {
    /// Zeroed blocks for `len` slots, ready to be written in place
    /// ([`Self::block_words_mut`]) before any renderer holds them.
    pub fn zeroed(len: usize, block_slots: usize, slot_words: usize) -> Self {
        assert!(
            block_slots > 0 && slot_words > 0,
            "a block holds at least one slot of at least one word"
        );
        let stored = len.max(1);
        let block_count = stored.div_ceil(block_slots);
        let mut blocks = Vec::with_capacity(block_count);
        let mut states = Vec::with_capacity(block_count);
        for k in 0..block_count {
            let slots = (stored - k * block_slots).min(block_slots);
            blocks.push(alloc_zeroed_block(slots, slot_words));
            states.push(BlockState::new(slots, slots));
        }
        Self {
            blocks,
            states,
            block_slots,
            slot_words,
            len,
        }
    }

    /// Empty field (`len() == 0`) with preallocated slot capacity in block 0 so
    /// subsequent [`Self::resize`] calls up to `initial_cap` avoid reallocations.
    pub fn empty_with_capacity(initial_cap: usize, block_slots: usize, slot_words: usize) -> Self {
        assert!(
            block_slots > 0 && slot_words > 0,
            "a block holds at least one slot of at least one word"
        );
        let cap = initial_cap.clamp(1, block_slots);
        Self {
            blocks: vec![alloc_zeroed_block(cap, slot_words)],
            states: vec![BlockState::new(1, cap)],
            block_slots,
            slot_words,
            len: 0,
        }
    }

    pub fn blocks(&self) -> &[Arc<[u32]>] {
        &self.blocks
    }

    /// Slots per block: the field's chunk capacity.
    pub fn block_slots(&self) -> usize {
        self.block_slots
    }

    pub fn slot_words(&self) -> usize {
        self.slot_words
    }

    /// Live slots (`0` for an empty field, which still binds one zeroed slot).
    pub fn len(&self) -> usize {
        self.len
    }

    pub fn is_empty(&self) -> bool {
        self.len == 0
    }

    /// Block `k`'s version: bumped by every write into it (blocks as first
    /// filled are version 0).
    pub fn version(&self, k: usize) -> u64 {
        self.states[k].version
    }

    /// Block `k`'s clean-baseline version (last [`Self::mark_clean`]).
    pub fn dirty_base(&self, k: usize) -> u64 {
        self.states[k].dirty_base
    }

    /// Coalesced dirty slot range within block `k`, or `None` when clean.
    pub fn dirty_range(&self, k: usize) -> Option<Range<usize>> {
        let st = &self.states[k];
        let hi = st.dirty_hi.min(st.len);
        (st.dirty_lo < hi).then_some(st.dirty_lo..hi)
    }

    /// Live slots stored in block `k` (`>= 1` on block 0 even when `self.is_empty()`).
    pub fn block_len(&self, k: usize) -> usize {
        self.states[k].len
    }

    /// Allocated slot capacity of block `k` (`>= block_len(k)`).
    pub fn block_cap(&self, k: usize) -> usize {
        self.states[k].cap
    }

    /// Compute the minimal GPU upload needed for block `k` given the consumer's
    /// last synced `(uploaded_version, uploaded_cap)`.
    pub fn plan_upload(
        &self,
        k: usize,
        uploaded_version: u64,
        uploaded_cap: usize,
    ) -> BlockUploadPlan {
        let st = &self.states[k];
        if st.cap != uploaded_cap {
            return BlockUploadPlan::Reallocate {
                cap_slots: st.cap,
                live_slots: st.len,
            };
        }
        if st.version == uploaded_version {
            return BlockUploadPlan::UpToDate;
        }
        if st.dirty_base == uploaded_version {
            let lo = st.dirty_lo.min(st.len);
            let hi = st.dirty_hi.min(st.len);
            if lo < hi {
                return BlockUploadPlan::SubRange { slots: lo..hi };
            }
            return BlockUploadPlan::UpToDate;
        }
        BlockUploadPlan::SubRange { slots: 0..st.len }
    }

    /// Mark block `k` clean after uploading up to `version`.
    pub fn mark_clean(&mut self, k: usize, version: u64) {
        self.states[k].mark_clean(version);
    }

    /// Every block's live words, writable, for the producer that fills them right
    /// after [`Self::zeroed`]. Panics if anything else holds a block: once a
    /// renderer may hold them, writes go through [`Self::write`] / [`Self::write_slice`].
    pub fn block_words_mut(&mut self) -> Vec<&mut [u32]> {
        let slot_words = self.slot_words;
        self.blocks
            .iter_mut()
            .zip(&self.states)
            .map(|(b, st)| {
                let slice = Arc::get_mut(b)
                    .expect("a block is written in place only before anything else holds it");
                &mut slice[..st.len * slot_words]
            })
            .collect()
    }

    /// Resize the live slot count to `new_len`, preserving existing slots in
    /// `0..min(old_len, new_len)` and zeroing newly exposed slots when growing.
    ///
    /// Shrinking within the trailing block's capacity does not reallocate.
    /// Growing uses amortized 2× capacity on the trailing block (capped at
    /// `block_slots`), appending new blocks as needed.
    pub fn resize(&mut self, new_len: usize) {
        let old_len = self.len;
        if new_len == old_len {
            return;
        }

        let stored = new_len.max(1);
        let need_blocks = stored.div_ceil(self.block_slots);

        if new_len < old_len {
            self.blocks.truncate(need_blocks);
            self.states.truncate(need_blocks);
            let last = need_blocks - 1;
            let new_last_len = stored - last * self.block_slots;
            let st = &mut self.states[last];
            st.len = new_last_len;
            if new_len == 0 {
                // Keep the sentinel slot 0 zeroed so an empty field binds clean blank data.
                let block = Arc::make_mut(&mut self.blocks[0]);
                block[..self.slot_words].fill(0);
                st.mark_dirty(0, 1);
            } else {
                st.dirty_hi = st.dirty_hi.min(new_last_len);
                if st.dirty_lo >= st.dirty_hi {
                    st.dirty_lo = usize::MAX;
                    st.dirty_hi = 0;
                }
            }
            self.len = new_len;
            return;
        }

        // Growing (`new_len > old_len`).
        let old_blocks = self.blocks.len();
        let last_existing = old_blocks - 1;
        let old_last_live = if old_len == 0 {
            0
        } else {
            old_len - last_existing * self.block_slots
        };
        let target_last_len = (new_len - last_existing * self.block_slots).min(self.block_slots);
        let target_last_cap = if need_blocks > old_blocks {
            self.block_slots
        } else {
            target_last_len
                .next_power_of_two()
                .min(self.block_slots)
                .max(target_last_len)
        };

        if target_last_len <= self.states[last_existing].cap {
            if target_last_len > old_last_live {
                let block = Arc::make_mut(&mut self.blocks[last_existing]);
                block[old_last_live * self.slot_words..target_last_len * self.slot_words].fill(0);
                let st = &mut self.states[last_existing];
                st.len = target_last_len;
                st.mark_dirty(old_last_live, target_last_len);
            }
        } else {
            let mut fresh = alloc_zeroed_block(target_last_cap, self.slot_words);
            let dst = Arc::get_mut(&mut fresh).expect("fresh Arc is unique");
            if old_last_live > 0 {
                let copy_words = old_last_live * self.slot_words;
                dst[..copy_words].copy_from_slice(&self.blocks[last_existing][..copy_words]);
            }
            self.blocks[last_existing] = fresh;
            let st = &mut self.states[last_existing];
            st.cap = target_last_cap;
            st.len = target_last_len;
            st.dirty_base = u64::MAX;
            st.mark_dirty(0, target_last_len);
        }

        for k in old_blocks..need_blocks {
            let b_len = (new_len - k * self.block_slots).min(self.block_slots);
            let b_cap = if k + 1 < need_blocks {
                self.block_slots
            } else {
                b_len.next_power_of_two().min(self.block_slots).max(b_len)
            };
            self.blocks.push(alloc_zeroed_block(b_cap, self.slot_words));
            let mut st = BlockState::new(b_len, b_cap);
            st.dirty_base = u64::MAX;
            st.mark_dirty(0, b_len);
            self.states.push(st);
        }

        self.len = new_len;
    }

    /// Write `words` into slot `slot` from word `word` on (they must stay
    /// inside the slot), copying the block first if anything else holds it.
    pub fn write(&mut self, slot: u32, word: usize, words: &[u32]) {
        assert!(
            word + words.len() <= self.slot_words,
            "a slot write stays inside its slot"
        );
        let (k, local_slot) = self.locate_slot(slot);
        let at = local_slot * self.slot_words;
        let block = Arc::make_mut(&mut self.blocks[k]);
        block[at + word..at + word + words.len()].copy_from_slice(words);
        self.states[k].mark_dirty(local_slot, local_slot + 1);
    }

    /// Zero-allocation bulk write of contiguous whole slots starting at `first_slot`.
    /// `words.len()` must be a multiple of `self.slot_words()`. Straddles block
    /// boundaries cleanly with one `Arc::make_mut` + one `copy_from_slice` per block.
    pub fn write_slice(&mut self, first_slot: u32, words: &[u32]) {
        assert_eq!(
            words.len() % self.slot_words,
            0,
            "write_slice expects whole slots ({} words/slot), got {} words",
            self.slot_words,
            words.len()
        );
        let count = words.len() / self.slot_words;
        if count == 0 {
            return;
        }
        let start = first_slot as usize;
        let end = start + count;
        assert!(
            end <= self.len.max(1),
            "write_slice {start}..{end} past the field's {} slots",
            self.len
        );

        let mut cursor = start;
        while cursor < end {
            let k = cursor / self.block_slots;
            let local_lo = cursor % self.block_slots;
            let take = (end - cursor).min(self.block_slots - local_lo);
            let local_hi = local_lo + take;

            let src_lo = (cursor - start) * self.slot_words;
            let src_hi = src_lo + take * self.slot_words;
            let dst_lo = local_lo * self.slot_words;
            let dst_hi = local_hi * self.slot_words;

            let block = Arc::make_mut(&mut self.blocks[k]);
            block[dst_lo..dst_hi].copy_from_slice(&words[src_lo..src_hi]);
            self.states[k].mark_dirty(local_lo, local_hi);
            cursor += take;
        }
    }

    /// Zero-allocation bulk write of a single `u32` word at offset `word` across
    /// contiguous slots starting at `first_slot` (clamped to `self.len()`).
    pub fn write_field_slice(&mut self, first_slot: u32, word: usize, values: &[u32]) {
        assert!(word < self.slot_words, "word {word} past slot_words");
        let start = first_slot as usize;
        if start >= self.len || values.is_empty() {
            return;
        }
        let count = values.len().min(self.len - start);
        let end = start + count;
        let mut cursor = start;
        while cursor < end {
            let k = cursor / self.block_slots;
            let local_lo = cursor % self.block_slots;
            let take = (end - cursor).min(self.block_slots - local_lo);
            let local_hi = local_lo + take;

            let block = Arc::make_mut(&mut self.blocks[k]);
            let src_off = cursor - start;
            for i in 0..take {
                block[(local_lo + i) * self.slot_words + word] = values[src_off + i];
            }
            self.states[k].mark_dirty(local_lo, local_hi);
            cursor += take;
        }
    }

    /// Zero contiguous whole slots `first_slot .. first_slot + count` (clamped to `self.len()`).
    pub fn clear_range(&mut self, first_slot: u32, count: usize) {
        let start = first_slot as usize;
        if start >= self.len || count == 0 {
            return;
        }
        let end = (start + count).min(self.len);
        let mut cursor = start;
        while cursor < end {
            let k = cursor / self.block_slots;
            let local_lo = cursor % self.block_slots;
            let take = (end - cursor).min(self.block_slots - local_lo);
            let local_hi = local_lo + take;

            let block = Arc::make_mut(&mut self.blocks[k]);
            block[local_lo * self.slot_words..local_hi * self.slot_words].fill(0);
            self.states[k].mark_dirty(local_lo, local_hi);
            cursor += take;
        }
    }

    /// Slot `slot`'s words.
    pub fn slot(&self, slot: u32) -> &[u32] {
        let (k, local_slot) = self.locate_slot(slot);
        let at = local_slot * self.slot_words;
        &self.blocks[k][at..at + self.slot_words]
    }

    fn locate_slot(&self, slot: u32) -> (usize, usize) {
        let slot = slot as usize;
        assert!(
            slot < self.len.max(1),
            "slot {slot} past the field's {} slots",
            self.len
        );
        (slot / self.block_slots, slot % self.block_slots)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn blocks_cover_the_slots_and_only_the_last_is_short() {
        let slots = HostSlots::zeroed(10, 4, 5);
        let lens: Vec<usize> = (0..slots.blocks().len())
            .map(|k| slots.block_len(k))
            .collect();
        assert_eq!(lens, [4, 4, 2]);
        assert_eq!(slots.blocks()[2].len(), 10, "two slots of five words");
        let empty = HostSlots::zeroed(0, 4, 5);
        assert_eq!(
            (empty.len(), empty.blocks().len(), empty.block_len(0)),
            (0, 1, 1),
            "an empty field stores one zeroed slot"
        );
    }

    #[test]
    fn a_held_block_is_copied_and_only_that_block() {
        let mut slots = HostSlots::zeroed(8, 4, 5);
        let held: Vec<Arc<[u32]>> = slots.blocks().to_vec();
        slots.write(5, 3, &[7, 9]);
        assert!(
            Arc::ptr_eq(&held[0], &slots.blocks()[0]),
            "the untouched block is the same allocation"
        );
        assert!(
            !Arc::ptr_eq(&held[1], &slots.blocks()[1]),
            "the written block is a fresh one"
        );
        assert_eq!(held[1][5 + 3], 0, "the holder's copy is unchanged");
        assert_eq!(slots.slot(5), [0, 0, 0, 7, 9]);
        drop(held);
        let before = Arc::as_ptr(&slots.blocks()[1]);
        slots.write(4, 0, &[1]);
        assert!(
            std::ptr::addr_eq(before, Arc::as_ptr(&slots.blocks()[1])),
            "an unshared block is written in place"
        );
        assert_eq!(slots.slot(4), [1, 0, 0, 0, 0]);
        assert_eq!(
            (slots.version(0), slots.version(1)),
            (0, 2),
            "two writes into block 1, none into block 0"
        );
    }

    #[test]
    fn dirty_subrange_for_one_terminal_row_uploads_2400_bytes_not_5mb() {
        // Simulates a 262,144-slot block (5.24 MiB at 20 B/slot) where a single
        // 120-col terminal row (row 7: slots 840..960) is updated via write_slice.
        let block_slots = 262_144;
        let mut slots = HostSlots::zeroed(block_slots, block_slots, 5);
        let cap = slots.block_cap(0);
        let mut uploaded_ver = slots.version(0);

        // Initial clean state: UpToDate (0 bytes).
        assert_eq!(
            slots.plan_upload(0, uploaded_ver, cap),
            BlockUploadPlan::UpToDate
        );

        // Write 120 contiguous slots (5 words each = 600 words = 2,400 bytes).
        let row_words = vec![0xABCD_1234u32; 120 * 5];
        slots.write_slice(840, &row_words);

        let plan = slots.plan_upload(0, uploaded_ver, cap);
        assert_eq!(plan, BlockUploadPlan::SubRange { slots: 840..960 });
        if let BlockUploadPlan::SubRange { slots: range } = plan {
            let bytes = (range.end - range.start) * slots.slot_words() * 4;
            assert_eq!(
                bytes, 2_400,
                "1 dirty 120-col row must upload exactly 2,400 B (not 5.24 MiB)"
            );
        }

        // After mark_clean, subsequent sync is UpToDate.
        uploaded_ver = slots.version(0);
        slots.mark_clean(0, uploaded_ver);
        assert_eq!(
            slots.plan_upload(0, uploaded_ver, cap),
            BlockUploadPlan::UpToDate
        );

        // Next frame modifies row 2 (slots 240..360): only row 2 is dirty, not 240..960!
        slots.write_slice(240, &row_words);
        assert_eq!(
            slots.plan_upload(0, uploaded_ver, cap),
            BlockUploadPlan::SubRange { slots: 240..360 }
        );

        // A second consumer that missed the earlier clean (stale uploaded_version = 0)
        // safely falls back to uploading the whole block rather than dropping row 7.
        assert_eq!(
            slots.plan_upload(0, 0, cap),
            BlockUploadPlan::SubRange {
                slots: 0..block_slots
            }
        );
    }

    #[test]
    fn dynamic_resize_grows_amortized_and_shrinks_without_realloc() {
        let mut slots = HostSlots::empty_with_capacity(64, 128, 5);
        assert_eq!(
            (slots.len(), slots.block_len(0), slots.block_cap(0)),
            (0, 1, 64)
        );

        // Grow within initial capacity: zero allocation, same Arc ptr.
        let ptr0 = Arc::as_ptr(&slots.blocks()[0]);
        slots.resize(40);
        assert_eq!(
            (slots.len(), slots.block_len(0), slots.block_cap(0)),
            (40, 40, 64)
        );
        assert!(std::ptr::addr_eq(ptr0, Arc::as_ptr(&slots.blocks()[0])));

        // Write slot 35, shrink to 20 (no realloc), grow back to 40: slot 35 must be re-zeroed!
        slots.write(35, 0, &[42, 43, 44, 45, 46]);
        slots.resize(20);
        assert_eq!(
            (slots.len(), slots.block_len(0), slots.block_cap(0)),
            (20, 20, 64)
        );
        assert!(std::ptr::addr_eq(ptr0, Arc::as_ptr(&slots.blocks()[0])));
        slots.resize(40);
        assert_eq!(
            slots.slot(35),
            [0, 0, 0, 0, 0],
            "regrown slot is cleanly zeroed"
        );

        // Write slot 10, then grow past cap (64) and past block_slots (128) into block 1.
        slots.write(10, 0, &[1, 2, 3, 4, 5]);
        slots.resize(150);
        assert_eq!(slots.len(), 150);
        assert_eq!(slots.blocks().len(), 2);
        assert_eq!((slots.block_len(0), slots.block_cap(0)), (128, 128));
        assert_eq!((slots.block_len(1), slots.block_cap(1)), (22, 32));
        assert_eq!(
            slots.slot(10),
            [1, 2, 3, 4, 5],
            "existing data preserved across realloc"
        );
        assert_eq!(
            slots.plan_upload(0, 0, 64),
            BlockUploadPlan::Reallocate {
                cap_slots: 128,
                live_slots: 128
            }
        );

        // Straddling write_slice across blocks 0 and 1.
        let straddle = vec![9u32; 6 * 5];
        slots.write_slice(125, &straddle);
        assert_eq!(slots.slot(125), [9; 5]);
        assert_eq!(slots.slot(130), [9; 5]);
        assert_eq!(slots.dirty_range(0), Some(0..128));
    }

    #[test]
    fn appending_new_block_does_not_dirty_already_full_previous_block() {
        let mut slots = HostSlots::zeroed(4, 4, 5);
        let ptr0 = Arc::as_ptr(&slots.blocks()[0]);
        assert_eq!(slots.version(0), 0);
        slots.resize(6);
        assert_eq!(slots.blocks().len(), 2);
        assert!(std::ptr::addr_eq(ptr0, Arc::as_ptr(&slots.blocks()[0])));
        assert_eq!(slots.version(0), 0, "full block 0 must not be dirtied");
        assert_eq!(slots.dirty_range(0), None);
        assert_eq!(slots.dirty_range(1), Some(0..2));
    }
}
