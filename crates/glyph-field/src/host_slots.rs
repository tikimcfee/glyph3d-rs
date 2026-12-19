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

/// A sparse word-level write queued against a host block whose backing
/// `Arc<[u32]>` was released via [`HostSlots::release_clean_blocks`].
///
/// Applying these patches directly to the existing GPU chunk buffer (or on top
/// of a rehydrated host block) preserves all untouched words in the block.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ReleasedPatch {
    /// Write contiguous `u32` words starting at `start_word` within the block.
    WordRun { start_word: usize, words: Vec<u32> },
    /// Write one `u32` word at offset `word` inside each slot
    /// `first_slot..first_slot + values.len()` (block-local slot indices).
    FieldSlice {
        first_slot: usize,
        word: usize,
        values: Vec<u32>,
    },
    /// Zero whole slots `slots` (block-local slot indices).
    ClearSlots { slots: Range<usize> },
}

/// What a GPU sync needs to do for one block of [`HostSlots`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum BlockUploadPlan {
    /// Device copy is already at the block's current version and capacity.
    UpToDate,
    /// Block capacity changed (or is a brand-new chunk): allocate a buffer of
    /// `cap_slots` slots and upload `0..live_slots` (or GPU-copy + patch if the
    /// host block was released).
    Reallocate { cap_slots: usize, live_slots: usize },
    /// Buffer capacity is unchanged: upload only `slots` (`lo..hi`) in place.
    SubRange { slots: Range<usize> },
    /// Buffer capacity is unchanged, host backing was released, and sparse
    /// writes were recorded: apply [`HostSlots::released_patches`] directly to
    /// the device buffer without clobbering untouched words.
    ReleasedPatches,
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
    /// True once [`HostSlots::mark_clean`] has confirmed the current `version`
    /// is synced to the device (guards [`HostSlots::release_clean_blocks`] from
    /// releasing blocks that were never uploaded).
    synced_clean: bool,
    /// True once the block's host `Arc<[u32]>` has been released to free CPU RAM.
    released: bool,
    /// Chronological sparse edits recorded while `released == true`.
    released_patches: Vec<ReleasedPatch>,
    /// Live slots stored in this block (`>= 1` on block 0 so empty fields still
    /// bind one zeroed slot; `<= cap`).
    len: usize,
    /// Allocated slot capacity of `blocks[k]` (`blocks[k].len() == cap * slot_words`
    /// while resident; `0` while released).
    cap: usize,
}

impl BlockState {
    fn new(len: usize, cap: usize) -> Self {
        Self {
            version: 0,
            dirty_base: 0,
            dirty_lo: usize::MAX,
            dirty_hi: 0,
            synced_clean: false,
            released: false,
            released_patches: Vec::new(),
            len,
            cap,
        }
    }

    fn mark_dirty(&mut self, lo: usize, hi: usize) {
        if lo < hi {
            self.dirty_lo = self.dirty_lo.min(lo);
            self.dirty_hi = self.dirty_hi.max(hi);
        }
        self.synced_clean = false;
        self.version += 1;
    }

    fn mark_released_dirty(&mut self) {
        self.synced_clean = false;
        self.version += 1;
    }

    fn mark_clean(&mut self, version: u64) {
        if self.version == version {
            self.dirty_base = version;
            self.dirty_lo = usize::MAX;
            self.dirty_hi = 0;
            self.synced_clean = true;
            self.released_patches.clear();
        }
    }
}

fn empty_block() -> Arc<[u32]> {
    Arc::from([])
}

#[cfg(all(target_os = "linux", target_env = "gnu"))]
fn trim_freed_host_pages(freed_bytes: usize) {
    // glibc's dynamic M_MMAP_THRESHOLD rises up to 32 MiB on 64-bit Linux, so
    // 5 MiB HostSlots blocks can land in glibc's `brk`/arena heaps and stay
    // pinned in VmRSS after `drop` unless glibc returns free pages via
    // `madvise(MADV_DONTNEED)`. Trim once when releasing >= 1 MiB.
    if freed_bytes >= (1 << 20) {
        extern "C" {
            fn malloc_trim(pad: usize) -> std::ffi::c_int;
        }
        // SAFETY: `malloc_trim(0)` is a thread-safe GNU libc function that
        // returns unused pages in glibc's malloc arenas to the OS.
        unsafe {
            let _ = malloc_trim(0);
        }
    }
}

#[cfg(not(all(target_os = "linux", target_env = "gnu")))]
fn trim_freed_host_pages(_freed_bytes: usize) {}

fn apply_patch_to_words(
    dst: &mut [u32],
    slot_words: usize,
    live_slots: usize,
    patch: &ReleasedPatch,
) -> Option<Range<usize>> {
    let live_words = (live_slots * slot_words).min(dst.len());
    match patch {
        ReleasedPatch::WordRun { start_word, words } => {
            let end_word = start_word.saturating_add(words.len()).min(live_words);
            if *start_word >= end_word {
                return None;
            }
            dst[*start_word..end_word].copy_from_slice(&words[..end_word - *start_word]);
            Some((*start_word / slot_words)..end_word.div_ceil(slot_words))
        }
        ReleasedPatch::FieldSlice {
            first_slot,
            word,
            values,
        } => {
            let end_slot = first_slot.saturating_add(values.len()).min(live_slots);
            if *first_slot >= end_slot {
                return None;
            }
            for (i, &val) in values[..end_slot - *first_slot].iter().enumerate() {
                dst[(*first_slot + i) * slot_words + *word] = val;
            }
            Some(*first_slot..end_slot)
        }
        ReleasedPatch::ClearSlots { slots } => {
            let lo = slots.start.min(live_slots);
            let hi = slots.end.min(live_slots);
            if lo >= hi {
                return None;
            }
            dst[lo * slot_words..hi * slot_words].fill(0);
            Some(lo..hi)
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

    /// True if block `k`'s host `Arc<[u32]>` backing has been released via
    /// [`Self::release_clean_blocks`].
    pub fn is_block_released(&self, k: usize) -> bool {
        self.states[k].released
    }

    /// Number of blocks whose host backing is currently released.
    pub fn released_block_count(&self) -> usize {
        self.states.iter().filter(|st| st.released).count()
    }

    /// Total host memory currently resident across all blocks (in bytes).
    /// Drops to `0` once every block has been released via [`Self::release_clean_blocks`].
    pub fn resident_bytes(&self) -> usize {
        self.blocks
            .iter()
            .map(|b| b.len() * std::mem::size_of::<u32>())
            .sum()
    }

    /// Pending sparse patches queued against released block `k` since its last
    /// [`Self::mark_clean`]. Empty for resident or clean blocks.
    pub fn released_patches(&self, k: usize) -> &[ReleasedPatch] {
        &self.states[k].released_patches
    }

    /// Release host CPU memory for every block that is clean and has already
    /// been marked clean after GPU upload ([`Self::mark_clean`]), returning the
    /// number of host bytes released.
    ///
    /// Dirty blocks and blocks that have never been marked clean are left
    /// resident. `len()`, `block_len(k)`, `block_cap(k)`, and `blocks().len()`
    /// remain unchanged; any later sparse writes against a released block queue
    /// [`ReleasedPatch`] entries applied directly to the existing GPU buffer on
    /// sync (or replayed by [`Self::rehydrate_block`]).
    pub fn release_clean_blocks(&mut self) -> usize {
        let mut freed = 0usize;
        for (block, st) in self.blocks.iter_mut().zip(&mut self.states) {
            if !st.released
                && st.synced_clean
                && st.version == st.dirty_base
                && st.dirty_lo >= st.dirty_hi
                && st.released_patches.is_empty()
            {
                freed += block.len() * std::mem::size_of::<u32>();
                *block = empty_block();
                st.released = true;
            }
        }
        trim_freed_host_pages(freed);
        freed
    }

    /// Restore host residency for released block `k` from `words` (either
    /// `block_len(k) * slot_words` live words or `block_cap(k) * slot_words`
    /// full-capacity words), replaying any queued [`ReleasedPatch`] writes on
    /// top so pending edits are preserved.
    pub fn rehydrate_block(&mut self, k: usize, mut words: Vec<u32>) {
        let st = &mut self.states[k];
        let live_words = st.len * self.slot_words;
        let cap_words = st.cap * self.slot_words;
        assert!(
            words.len() == live_words || words.len() == cap_words,
            "rehydrate_block({k}) expected {live_words} (live) or {cap_words} (cap) words, got {}",
            words.len()
        );
        words.resize(cap_words, 0);
        let patches = std::mem::take(&mut st.released_patches);
        for patch in &patches {
            if let Some(range) = apply_patch_to_words(&mut words, self.slot_words, st.len, patch) {
                st.dirty_lo = st.dirty_lo.min(range.start);
                st.dirty_hi = st.dirty_hi.max(range.end);
            }
        }
        self.blocks[k] = Arc::from(words);
        st.released = false;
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
        if st.released {
            assert_eq!(
                st.dirty_base, uploaded_version,
                "released host block {k} cannot be synced from stale consumer version {uploaded_version} (clean base is {}); call rehydrate_block first",
                st.dirty_base
            );
            if st.released_patches.is_empty() {
                return BlockUploadPlan::UpToDate;
            }
            return BlockUploadPlan::ReleasedPatches;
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
            .enumerate()
            .map(|(k, (b, st))| {
                assert!(
                    !st.released,
                    "host block {k} was released; rehydrate_block before mutable block access"
                );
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
                if st.released {
                    st.released_patches
                        .push(ReleasedPatch::ClearSlots { slots: 0..1 });
                    st.mark_released_dirty();
                } else {
                    let block = Arc::make_mut(&mut self.blocks[0]);
                    block[..self.slot_words].fill(0);
                    st.mark_dirty(0, 1);
                }
            } else if !st.released {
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

        if self.states[last_existing].released {
            let st = &mut self.states[last_existing];
            if target_last_len <= st.cap {
                if target_last_len > old_last_live {
                    st.len = target_last_len;
                    st.released_patches.push(ReleasedPatch::ClearSlots {
                        slots: old_last_live..target_last_len,
                    });
                    st.mark_released_dirty();
                }
            } else {
                st.cap = target_last_cap;
                st.len = target_last_len;
                if target_last_len > old_last_live {
                    st.released_patches.push(ReleasedPatch::ClearSlots {
                        slots: old_last_live..target_last_len,
                    });
                }
                st.mark_released_dirty();
            }
        } else if target_last_len <= self.states[last_existing].cap {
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
    /// If the block's host backing was released, records a sparse
    /// [`ReleasedPatch::WordRun`] instead of allocating a full block.
    pub fn write(&mut self, slot: u32, word: usize, words: &[u32]) {
        assert!(
            word + words.len() <= self.slot_words,
            "a slot write stays inside its slot"
        );
        let (k, local_slot) = self.locate_slot(slot);
        let at = local_slot * self.slot_words;
        if self.states[k].released {
            if !words.is_empty() {
                self.states[k]
                    .released_patches
                    .push(ReleasedPatch::WordRun {
                        start_word: at + word,
                        words: words.to_vec(),
                    });
            }
            self.states[k].mark_released_dirty();
            return;
        }
        let block = Arc::make_mut(&mut self.blocks[k]);
        block[at + word..at + word + words.len()].copy_from_slice(words);
        self.states[k].mark_dirty(local_slot, local_slot + 1);
    }

    /// Zero-allocation bulk write of contiguous whole slots starting at `first_slot`.
    /// `words.len()` must be a multiple of `self.slot_words()`. Straddles block
    /// boundaries cleanly with one `Arc::make_mut` + one `copy_from_slice` per block.
    /// Released blocks record sparse [`ReleasedPatch::WordRun`] entries.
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

            if self.states[k].released {
                self.states[k]
                    .released_patches
                    .push(ReleasedPatch::WordRun {
                        start_word: dst_lo,
                        words: words[src_lo..src_hi].to_vec(),
                    });
                self.states[k].mark_released_dirty();
            } else {
                let block = Arc::make_mut(&mut self.blocks[k]);
                block[dst_lo..dst_hi].copy_from_slice(&words[src_lo..src_hi]);
                self.states[k].mark_dirty(local_lo, local_hi);
            }
            cursor += take;
        }
    }

    /// Zero-allocation bulk write of a single `u32` word at offset `word` across
    /// contiguous slots starting at `first_slot` (clamped to `self.len()`).
    /// Released blocks record sparse [`ReleasedPatch::FieldSlice`] entries.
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
            let src_off = cursor - start;

            if self.states[k].released {
                self.states[k]
                    .released_patches
                    .push(ReleasedPatch::FieldSlice {
                        first_slot: local_lo,
                        word,
                        values: values[src_off..src_off + take].to_vec(),
                    });
                self.states[k].mark_released_dirty();
            } else {
                let block = Arc::make_mut(&mut self.blocks[k]);
                for i in 0..take {
                    block[(local_lo + i) * self.slot_words + word] = values[src_off + i];
                }
                self.states[k].mark_dirty(local_lo, local_hi);
            }
            cursor += take;
        }
    }

    /// Zero contiguous whole slots `first_slot .. first_slot + count` (clamped to `self.len()`).
    /// Released blocks record sparse [`ReleasedPatch::ClearSlots`] entries.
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

            if self.states[k].released {
                self.states[k]
                    .released_patches
                    .push(ReleasedPatch::ClearSlots {
                        slots: local_lo..local_hi,
                    });
                self.states[k].mark_released_dirty();
            } else {
                let block = Arc::make_mut(&mut self.blocks[k]);
                block[local_lo * self.slot_words..local_hi * self.slot_words].fill(0);
                self.states[k].mark_dirty(local_lo, local_hi);
            }
            cursor += take;
        }
    }

    /// Slot `slot`'s words, or `None` if its block's host backing was released
    /// via [`Self::release_clean_blocks`].
    pub fn try_slot(&self, slot: u32) -> Option<&[u32]> {
        let (k, local_slot) = self.locate_slot(slot);
        if self.states[k].released {
            return None;
        }
        let at = local_slot * self.slot_words;
        Some(&self.blocks[k][at..at + self.slot_words])
    }

    /// Slot `slot`'s words.
    ///
    /// # Panics
    /// Panics if `slot` is out of bounds or if its block's host backing was
    /// released via [`Self::release_clean_blocks`] (use [`Self::try_slot`] or
    /// [`Self::rehydrate_block`] when host blocks may be released).
    pub fn slot(&self, slot: u32) -> &[u32] {
        self.try_slot(slot).expect(
            "slot block was released from host memory; check is_block_released or call rehydrate_block first",
        )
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

    #[test]
    fn release_clean_blocks_skips_unsynced_and_dirty_blocks_and_frees_clean_ones() {
        let mut slots = HostSlots::zeroed(10, 4, 5);
        let full_bytes = (4 + 4 + 2) * 5 * 4;
        assert_eq!(slots.resident_bytes(), full_bytes);

        // Before mark_clean, nothing has been uploaded yet -> release frees 0 B.
        assert_eq!(slots.release_clean_blocks(), 0);
        assert_eq!(slots.released_block_count(), 0);
        assert_eq!(slots.resident_bytes(), full_bytes);

        // Mark blocks 0 and 2 clean; dirty block 1 after marking it clean.
        slots.mark_clean(0, slots.version(0));
        slots.mark_clean(1, slots.version(1));
        slots.mark_clean(2, slots.version(2));
        slots.write(5, 3, &[0xAABB_CCDD]);

        // Only blocks 0 (4 slots = 80 B) and 2 (2 slots = 40 B) are released.
        let freed = slots.release_clean_blocks();
        assert_eq!(freed, (4 + 2) * 5 * 4);
        assert!(slots.is_block_released(0));
        assert!(!slots.is_block_released(1));
        assert!(slots.is_block_released(2));
        assert_eq!(slots.released_block_count(), 2);
        assert_eq!(slots.resident_bytes(), 4 * 5 * 4);
        assert_eq!(slots.len(), 10);
        assert_eq!(
            (slots.block_len(0), slots.block_cap(0)),
            (4, 4),
            "released block preserves len and cap"
        );
        assert_eq!(slots.try_slot(0), None);
        assert_eq!(slots.try_slot(5), Some(&[0, 0, 0, 0xAABB_CCDD, 0][..]));
        assert_eq!(slots.try_slot(9), None);

        // Calling release_clean_blocks again is idempotent (0 B freed).
        assert_eq!(slots.release_clean_blocks(), 0);

        // Once block 1 is synced clean, release frees the remaining 80 B.
        let v1 = slots.version(1);
        slots.mark_clean(1, v1);
        assert_eq!(slots.release_clean_blocks(), 4 * 5 * 4);
        assert_eq!(slots.released_block_count(), 3);
        assert_eq!(slots.resident_bytes(), 0);
    }

    #[test]
    fn released_block_records_sparse_patches_and_rehydrates_cleanly() {
        let mut slots = HostSlots::zeroed(8, 4, 5);
        for s in 0..8u32 {
            let base = (s + 1) * 100;
            slots.write(s, 0, &[base, base + 1, base + 2, base + 3, base + 4]);
        }
        // Snapshot host words before release (simulating what lives in GPU VRAM).
        let gpu_block0 = slots.blocks()[0].to_vec();
        let gpu_block1 = slots.blocks()[1].to_vec();
        let v0 = slots.version(0);
        let v1 = slots.version(1);
        slots.mark_clean(0, v0);
        slots.mark_clean(1, v1);
        assert_eq!(slots.release_clean_blocks(), 8 * 5 * 4);
        assert_eq!(slots.plan_upload(0, v0, 4), BlockUploadPlan::UpToDate);

        // Sparse single-word write to slot 1 word 3 (color).
        slots.write(1, 3, &[0xDEAD_BEEF]);
        // Field-slice write across block boundary (slots 3..5 word 3).
        slots.write_field_slice(3, 3, &[0x1111_1111, 0x2222_2222]);
        // Whole-slot write to slot 6.
        slots.write_slice(6, &[10, 20, 30, 40, 50]);
        // Clear slot 2.
        slots.clear_range(2, 1);

        assert_eq!(
            slots.plan_upload(0, v0, 4),
            BlockUploadPlan::ReleasedPatches
        );
        assert_eq!(
            slots.plan_upload(1, v1, 4),
            BlockUploadPlan::ReleasedPatches
        );
        assert_eq!(slots.released_patches(0).len(), 3);
        assert_eq!(slots.released_patches(1).len(), 2);

        // Rehydrating replays pending patches onto the GPU snapshot without clobbering untouched words.
        slots.rehydrate_block(0, gpu_block0);
        slots.rehydrate_block(1, gpu_block1);
        assert_eq!(slots.released_block_count(), 0);
        assert_eq!(slots.slot(0), [100, 101, 102, 103, 104]);
        assert_eq!(slots.slot(1), [200, 201, 202, 0xDEAD_BEEF, 204]);
        assert_eq!(slots.slot(2), [0, 0, 0, 0, 0]);
        assert_eq!(slots.slot(3), [400, 401, 402, 0x1111_1111, 404]);
        assert_eq!(slots.slot(4), [500, 501, 502, 0x2222_2222, 504]);
        assert_eq!(slots.slot(5), [600, 601, 602, 603, 604]);
        assert_eq!(slots.slot(6), [10, 20, 30, 40, 50]);
        assert_eq!(slots.slot(7), [800, 801, 802, 803, 804]);
        assert_eq!(
            slots.plan_upload(0, v0, 4),
            BlockUploadPlan::SubRange { slots: 1..4 }
        );
        assert_eq!(
            slots.plan_upload(1, v1, 4),
            BlockUploadPlan::SubRange { slots: 0..3 }
        );
    }

    #[test]
    fn released_block_resize_shrink_and_grow_preserves_metadata_and_queues_clears() {
        let mut slots = HostSlots::empty_with_capacity(8, 8, 5);
        slots.resize(6);
        let v0 = slots.version(0);
        slots.mark_clean(0, v0);
        assert_eq!(slots.release_clean_blocks(), 8 * 5 * 4);

        // Shrink within released block, then grow back within cap: queues ClearSlots(3..7).
        slots.resize(3);
        assert_eq!(slots.len(), 3);
        assert_eq!((slots.block_len(0), slots.block_cap(0)), (3, 8));
        slots.resize(7);
        assert_eq!(slots.len(), 7);
        assert_eq!((slots.block_len(0), slots.block_cap(0)), (7, 8));
        assert_eq!(
            slots.released_patches(0),
            &[ReleasedPatch::ClearSlots { slots: 3..7 }]
        );
        assert_eq!(
            slots.plan_upload(0, v0, 8),
            BlockUploadPlan::ReleasedPatches
        );

        // Grow past block 0 into a fresh resident block 1.
        slots.resize(11);
        assert_eq!(slots.blocks().len(), 2);
        assert!(slots.is_block_released(0));
        assert!(!slots.is_block_released(1));
        assert_eq!((slots.block_len(0), slots.block_cap(0)), (8, 8));
        assert_eq!((slots.block_len(1), slots.block_cap(1)), (3, 4));

        // Shrink all the way to 0: sentinel slot 0 gets ClearSlots(0..1).
        slots.resize(0);
        assert_eq!(slots.len(), 0);
        assert_eq!(slots.blocks().len(), 1);
        assert_eq!(slots.block_len(0), 1);
        assert!(matches!(
            slots.released_patches(0).last(),
            Some(ReleasedPatch::ClearSlots { slots: r }) if *r == (0..1)
        ));
    }

    #[test]
    #[should_panic(expected = "released from host memory")]
    fn slot_on_released_block_panics_with_helpful_message() {
        let mut slots = HostSlots::zeroed(4, 4, 5);
        let v = slots.version(0);
        slots.mark_clean(0, v);
        slots.release_clean_blocks();
        let _ = slots.slot(0);
    }
}
