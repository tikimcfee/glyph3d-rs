//! The chunked slot buffers on a wgpu device and per-slot byte addressing,
//! for any [`SlotRecord`].
//!
//! Buffers are allocated with `STORAGE | VERTEX | COPY_DST | COPY_SRC` so the
//! exact same slot bytes serve both the desktop vertex-SSBO path (`@group(2)`)
//! and the GLES 3.1 vertex-instance fallback (`VertexStepMode::Instance`).
//!
//! [`SlotStorage::sync`] delegates to [`HostSlots::plan_upload`] to write ONLY
//! the dirty sub-range (`queue.write_buffer(&buf, lo * SLOT_BYTES, slice)`),
//! dynamically reallocating or appending chunks when [`HostSlots::resize`]
//! expands capacity.

use glyph_field::{BlockUploadPlan, HostSlots, ReleasedPatch, SlotRecord, UPLOAD_BATCH_BYTES};

use crate::{FieldLayouts, SlotChunk};

/// A mode's buffer labels, so captures and validation errors name the mode.
pub struct UploadLabels {
    /// The slot buffers: this, or `"{buffers} {i}/{n}"` when chunked.
    pub buffers: &'static str,
}

/// Desktop slot buffer usage: STORAGE for `@group(2)`, VERTEX for GLES instance-step
/// parity, COPY_DST for sub-range uploads, COPY_SRC for slot-dump verification readback.
pub const SLOT_USAGE: wgpu::BufferUsages = wgpu::BufferUsages::STORAGE
    .union(wgpu::BufferUsages::VERTEX)
    .union(wgpu::BufferUsages::COPY_DST)
    .union(wgpu::BufferUsages::COPY_SRC);

/// GLES 3.1 / WebGL2 downlevel slot buffer usage (`max_storage_buffers_per_shader_stage == 0`):
/// omits `STORAGE` so strict downlevel adapters never reject slot buffers.
pub const SLOT_USAGE_GLES: wgpu::BufferUsages = wgpu::BufferUsages::VERTEX
    .union(wgpu::BufferUsages::COPY_DST)
    .union(wgpu::BufferUsages::COPY_SRC);

/// Accounting returned by [`SlotStorage::sync`] and `GlyphFieldGpu::sync` so
/// callers and tests can observe exact upload volume and bind-group invalidations.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct SyncStats {
    /// Total slot bytes written via `queue.write_buffer` (sub-range or full).
    pub slot_bytes_uploaded: u64,
    /// Item-table bytes written via `queue.write_buffer`.
    pub item_bytes_uploaded: u64,
    /// Group-override bytes written via `queue.write_buffer`.
    pub override_bytes_uploaded: u64,
    /// Chunk indices whose GPU buffer was created or reallocated (need `@group(2)` rebuild).
    pub reallocated_chunks: Vec<usize>,
    /// True if the chunk count changed (chunks appended or truncated).
    pub chunk_count_changed: bool,
    /// True if the item-table or override-table buffer was reallocated (all chunks need `@group(2)` rebuild).
    pub tables_reallocated: bool,
}

impl SyncStats {
    /// Total bytes written across slots, item table, and group overrides.
    pub const fn total_bytes_uploaded(&self) -> u64 {
        self.slot_bytes_uploaded + self.item_bytes_uploaded + self.override_bytes_uploaded
    }
}

/// A queued write's staging range, handed to the rayon worker that fills it.
struct StagingRange<'a>(wgpu::WriteOnly<'a, [u8]>);

// SAFETY: the range is the only access to its bytes for `'a` (its view is
// borrowed mutably for as long), and bytes are `Send`: moving it to another
// thread is moving a `&mut [u8]`.
unsafe impl Send for StagingRange<'_> {}

/// Where a field's slots live on the device: one buffer per host block.
pub struct SlotStorage<S: SlotRecord> {
    chunks: Vec<SlotChunk>,
    /// Live slots per chunk, mirrored out of `chunks`.
    chunk_counts: Vec<u32>,
    /// Slots per chunk (the cull/pick slot math keys on it).
    chunk_capacity: u32,
    glyph_count: u32,
    /// Per block, the host version the buffer currently holds.
    uploaded: Vec<u64>,
    buffer_usage: wgpu::BufferUsages,
    buffer_label: &'static str,
    _slot: std::marker::PhantomData<S>,
}

impl<S: SlotRecord> SlotStorage<S> {
    /// The slot stride in bytes.
    pub const SLOT_BYTES: u64 = std::mem::size_of::<S>() as u64;

    /// One buffer per host block, uploaded in bounded batches of `UPLOAD_BATCH_BYTES`.
    pub fn from_host_slots(
        device: &wgpu::Device,
        queue: &wgpu::Queue,
        slots: &HostSlots,
        labels: &UploadLabels,
        wait_limit: std::time::Duration,
    ) -> Self {
        assert_eq!(
            slots.slot_words() * 4,
            std::mem::size_of::<S>(),
            "host blocks hold this mode's slots ({} B), not {} words each",
            std::mem::size_of::<S>(),
            slots.slot_words()
        );
        for k in 0..slots.blocks().len() {
            assert!(
                !slots.is_block_released(k),
                "cannot construct SlotStorage from released host block {k}; upload before release_clean_blocks or rehydrate_block first"
            );
        }
        let buffer_usage = if FieldLayouts::supports_storage_buffers(device) {
            SLOT_USAGE
        } else {
            SLOT_USAGE_GLES
        };
        use rayon::prelude::*;
        let n = slots.blocks().len();
        let block_bytes = slots.block_slots() * slots.slot_words() * 4;
        let per_batch = (UPLOAD_BATCH_BYTES / block_bytes).max(1);
        let mut chunks = Vec::with_capacity(n);
        let mut in_flight: Option<wgpu::SubmissionIndex> = None;
        for (b, batch) in slots.blocks().chunks(per_batch).enumerate() {
            let buffers: Vec<wgpu::Buffer> = batch
                .iter()
                .enumerate()
                .map(|(i, block)| {
                    let k = b * per_batch + i;
                    let label = chunk_label(labels.buffers, k, n);
                    let bytes = std::mem::size_of_val::<[u32]>(block) as wgpu::BufferAddress;
                    device.create_buffer(&wgpu::BufferDescriptor {
                        label: Some(&label),
                        size: bytes,
                        usage: buffer_usage,
                        mapped_at_creation: false,
                    })
                })
                .collect();
            let mut views: Vec<wgpu::QueueWriteBufferView> = buffers
                .iter()
                .map(|buffer| {
                    let size = wgpu::BufferSize::new(buffer.size())
                        .expect("a host block holds at least one slot");
                    queue
                        .write_buffer_with(buffer, 0, size)
                        .expect("a slot buffer takes a write of its whole size")
                })
                .collect();
            let ranges: Vec<StagingRange<'_>> = views
                .iter_mut()
                .map(|view| StagingRange(view.slice(..)))
                .collect();
            ranges.into_par_iter().zip(batch.par_iter()).for_each(
                |(StagingRange(mut range), block)| {
                    range.copy_from_slice(bytemuck::cast_slice(block));
                },
            );
            drop(views);
            for (i, buffer) in buffers.into_iter().enumerate() {
                let k = b * per_batch + i;
                chunks.push(SlotChunk {
                    buffer,
                    offset: 0,
                    slots: slots.block_len(k) as u32,
                    cap_slots: slots.block_cap(k) as u32,
                });
            }
            let submitted = queue.submit([]);
            if let Some(previous) = in_flight.replace(submitted) {
                crate::wait_for(
                    device,
                    Some(previous),
                    wait_limit,
                    "the host-block upload's previous batch",
                );
            }
        }
        let chunk_counts = chunks.iter().map(|c| c.slots).collect();
        let uploaded = (0..slots.blocks().len())
            .map(|k| slots.version(k))
            .collect();
        Self {
            chunks,
            chunk_counts,
            chunk_capacity: slots.block_slots() as u32,
            glyph_count: slots.len() as u32,
            uploaded,
            buffer_usage,
            buffer_label: labels.buffers,
            _slot: std::marker::PhantomData,
        }
    }

    /// Bring device buffers up to `slots`: upload only dirty sub-ranges in place,
    /// reallocate/append chunks on capacity growth, and mark uploaded blocks clean.
    pub fn sync(
        &mut self,
        device: &wgpu::Device,
        queue: &wgpu::Queue,
        slots: &mut HostSlots,
    ) -> SyncStats {
        let stats = self.sync_readonly(device, queue, slots);
        for (k, &ver) in self.uploaded.iter().enumerate().take(slots.blocks().len()) {
            slots.mark_clean(k, ver);
        }
        stats
    }

    /// Same as [`Self::sync`] when the caller only holds `&HostSlots` (leaves
    /// host dirty ranges un-cleared; prefer [`Self::sync`] for streaming edits).
    pub fn sync_readonly(
        &mut self,
        device: &wgpu::Device,
        queue: &wgpu::Queue,
        slots: &HostSlots,
    ) -> SyncStats {
        let mut stats = SyncStats::default();
        let block_count = slots.blocks().len();
        let slot_words = slots.slot_words();

        if block_count < self.chunks.len() {
            self.chunks.truncate(block_count);
            self.chunk_counts.truncate(block_count);
            self.uploaded.truncate(block_count);
            stats.chunk_count_changed = true;
        }

        for k in 0..block_count {
            let now = slots.version(k);
            let live = slots.block_len(k);
            let cap = slots.block_cap(k);

            if k >= self.chunks.len() {
                let bytes = (cap as u64) * Self::SLOT_BYTES;
                let label = chunk_label(self.buffer_label, k, block_count);
                let buffer = device.create_buffer(&wgpu::BufferDescriptor {
                    label: Some(&label),
                    size: bytes,
                    usage: self.buffer_usage,
                    mapped_at_creation: false,
                });
                let live_words = &slots.blocks()[k][..live * slot_words];
                if !live_words.is_empty() {
                    let raw: &[u8] = bytemuck::cast_slice(live_words);
                    queue.write_buffer(&buffer, 0, raw);
                    stats.slot_bytes_uploaded += raw.len() as u64;
                }
                self.chunks.push(SlotChunk {
                    buffer,
                    offset: 0,
                    slots: live as u32,
                    cap_slots: cap as u32,
                });
                self.chunk_counts.push(live as u32);
                self.uploaded.push(now);
                stats.reallocated_chunks.push(k);
                stats.chunk_count_changed = true;
                continue;
            }

            let plan = slots.plan_upload(k, self.uploaded[k], self.chunks[k].cap_slots as usize);
            match plan {
                BlockUploadPlan::UpToDate => {}
                BlockUploadPlan::Reallocate {
                    cap_slots,
                    live_slots,
                } => {
                    let bytes = (cap_slots as u64) * Self::SLOT_BYTES;
                    let label = chunk_label(self.buffer_label, k, block_count);
                    let buffer = device.create_buffer(&wgpu::BufferDescriptor {
                        label: Some(&label),
                        size: bytes,
                        usage: self.buffer_usage,
                        mapped_at_creation: false,
                    });
                    if slots.is_block_released(k) {
                        let copy_slots = (self.chunks[k].slots as usize).min(live_slots);
                        let copy_bytes = (copy_slots as u64) * Self::SLOT_BYTES;
                        if copy_bytes > 0 {
                            let mut encoder =
                                device.create_command_encoder(&wgpu::CommandEncoderDescriptor {
                                    label: Some("released slot block grow copy"),
                                });
                            encoder.copy_buffer_to_buffer(
                                &self.chunks[k].buffer,
                                self.chunks[k].offset,
                                &buffer,
                                0,
                                copy_bytes,
                            );
                            queue.submit([encoder.finish()]);
                        }
                        stats.slot_bytes_uploaded += apply_released_patches(
                            queue,
                            &buffer,
                            slot_words,
                            live_slots,
                            slots.released_patches(k),
                        );
                    } else {
                        let live_words = &slots.blocks()[k][..live_slots * slot_words];
                        if !live_words.is_empty() {
                            let raw: &[u8] = bytemuck::cast_slice(live_words);
                            queue.write_buffer(&buffer, 0, raw);
                            stats.slot_bytes_uploaded += raw.len() as u64;
                        }
                    }
                    self.chunks[k] = SlotChunk {
                        buffer,
                        offset: 0,
                        slots: live_slots as u32,
                        cap_slots: cap_slots as u32,
                    };
                    stats.reallocated_chunks.push(k);
                }
                BlockUploadPlan::SubRange { slots: range } => {
                    let byte_off = (range.start as u64) * Self::SLOT_BYTES;
                    let word_lo = range.start * slot_words;
                    let word_hi = range.end * slot_words;
                    let raw: &[u8] = bytemuck::cast_slice(&slots.blocks()[k][word_lo..word_hi]);
                    if !raw.is_empty() {
                        queue.write_buffer(&self.chunks[k].buffer, byte_off, raw);
                        stats.slot_bytes_uploaded += raw.len() as u64;
                    }
                }
                BlockUploadPlan::ReleasedPatches => {
                    stats.slot_bytes_uploaded += apply_released_patches(
                        queue,
                        &self.chunks[k].buffer,
                        slot_words,
                        live,
                        slots.released_patches(k),
                    );
                }
            }

            self.chunks[k].slots = live as u32;
            self.chunk_counts[k] = live as u32;
            self.uploaded[k] = now;
        }

        self.glyph_count = slots.len() as u32;
        stats
    }

    pub fn chunks(&self) -> &[SlotChunk] {
        &self.chunks
    }

    pub fn chunk_counts(&self) -> &[u32] {
        &self.chunk_counts
    }

    pub fn chunk_capacity(&self) -> u32 {
        self.chunk_capacity
    }

    pub fn glyph_count(&self) -> u32 {
        self.glyph_count
    }

    /// The buffer holding `slot` and the byte address of `slot`'s first byte
    /// plus `field_offset` within it.
    pub fn address(&self, slot: u32, field_offset: u64) -> (&wgpu::Buffer, u64) {
        let chunk = &self.chunks[(slot / self.chunk_capacity) as usize];
        let local = (slot % self.chunk_capacity) as u64;
        (
            &chunk.buffer,
            chunk.offset + local * Self::SLOT_BYTES + field_offset,
        )
    }
}

fn apply_released_patches(
    queue: &wgpu::Queue,
    buffer: &wgpu::Buffer,
    slot_words: usize,
    live_slots: usize,
    patches: &[ReleasedPatch],
) -> u64 {
    const ZERO_CHUNK: [u8; 4096] = [0u8; 4096];
    let live_words = live_slots * slot_words;
    let mut uploaded = 0u64;
    for patch in patches {
        match patch {
            ReleasedPatch::WordRun { start_word, words } => {
                let end_word = start_word.saturating_add(words.len()).min(live_words);
                if *start_word < end_word {
                    let raw: &[u8] = bytemuck::cast_slice(&words[..end_word - *start_word]);
                    queue.write_buffer(buffer, (*start_word as u64) * 4, raw);
                    uploaded += raw.len() as u64;
                }
            }
            ReleasedPatch::FieldSlice {
                first_slot,
                word,
                values,
            } => {
                let end_slot = first_slot.saturating_add(values.len()).min(live_slots);
                if *first_slot < end_slot {
                    for (i, val) in values[..end_slot - *first_slot].iter().enumerate() {
                        let byte_off = (((*first_slot + i) * slot_words + *word) as u64) * 4;
                        queue.write_buffer(buffer, byte_off, bytemuck::bytes_of(val));
                        uploaded += 4;
                    }
                }
            }
            ReleasedPatch::ClearSlots { slots } => {
                let lo = slots.start.min(live_slots);
                let hi = slots.end.min(live_slots);
                if lo < hi {
                    let mut byte_off = ((lo * slot_words) as u64) * 4;
                    let mut remaining = (hi - lo) * slot_words * 4;
                    while remaining > 0 {
                        let chunk = remaining.min(ZERO_CHUNK.len());
                        queue.write_buffer(buffer, byte_off, &ZERO_CHUNK[..chunk]);
                        byte_off += chunk as u64;
                        remaining -= chunk;
                        uploaded += chunk as u64;
                    }
                }
            }
        }
    }
    uploaded
}

fn chunk_label(base: &str, k: usize, n: usize) -> String {
    if n <= 1 {
        base.to_string()
    } else {
        format!("{base} {k}/{n}")
    }
}
