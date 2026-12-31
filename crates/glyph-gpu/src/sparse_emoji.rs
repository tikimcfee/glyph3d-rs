//! GPU owner ([`SparseEmojiTexture`]) for the sparse, dynamically growing
//! `Rgba8UnormSrgb` `D2Array` colour-emoji atlas fed by [`glyph_text::SparseEmojiSource`].

use glyph_field::EmojiAtlasParams;
use glyph_text::sparse_emoji::{
    gles_safe_d2_array_layers, plan_cell_upload_rects, PendingEmojiCell, SparseEmojiGrid,
    SparseEmojiSource,
};

/// Minimum pending cell count above which [`SparseEmojiTexture::sync`] merges contiguous
/// per-layer cell runs into 2D staging rectangles instead of emitting individual cell blits.
const BULK_UPLOAD_THRESHOLD: usize = 4;

fn create_d2_array_texture(
    device: &wgpu::Device,
    label: &str,
    width: u32,
    height: u32,
    layers: u32,
    mip_levels: u32,
) -> (wgpu::Texture, wgpu::TextureView) {
    let alloc_layers = gles_safe_d2_array_layers(layers);
    let texture = device.create_texture(&wgpu::TextureDescriptor {
        label: Some(label),
        size: wgpu::Extent3d {
            width,
            height,
            depth_or_array_layers: alloc_layers,
        },
        mip_level_count: mip_levels,
        sample_count: 1,
        dimension: wgpu::TextureDimension::D2,
        format: wgpu::TextureFormat::Rgba8UnormSrgb,
        usage: wgpu::TextureUsages::TEXTURE_BINDING
            | wgpu::TextureUsages::COPY_DST
            | wgpu::TextureUsages::COPY_SRC,
        view_formats: &[],
    });
    let view = texture.create_view(&wgpu::TextureViewDescriptor {
        label: Some(label),
        dimension: Some(wgpu::TextureViewDimension::D2Array),
        ..Default::default()
    });
    (texture, view)
}

/// Sparse, dynamically growing GPU `Rgba8UnormSrgb` `D2Array` colour-emoji texture.
///
/// Starts as a `1×1×2` transparent placeholder (0 emoji VRAM at startup), grows along
/// `8×2 (1 layer) → 8×4 → 8×8 (1 layer) → 8×8 × N layers` via GPU-to-GPU copies across all
/// mip levels, and uploads only newly decoded cells from [`SparseEmojiSource`].
pub struct SparseEmojiTexture {
    texture: wgpu::Texture,
    view: wgpu::TextureView,
    sampler: wgpu::Sampler,
    params: EmojiAtlasParams,
    params_buffer: wgpu::Buffer,
    grid: SparseEmojiGrid,
    revision: u64,
}

impl SparseEmojiTexture {
    /// Allocate the initial `1×1×2` transparent placeholder texture (2 layers so `wgpu_hal::gles`
    /// always backs it with `GL_TEXTURE_2D_ARRAY`), trilinear clamping sampler, and 32-byte
    /// [`EmojiAtlasParams`] uniform buffer.
    pub fn new(device: &wgpu::Device, queue: &wgpu::Queue) -> Self {
        use wgpu::util::DeviceExt;

        let placeholder_layers = gles_safe_d2_array_layers(1);
        let (texture, view) = create_d2_array_texture(
            device,
            "sparse emoji (placeholder)",
            1,
            1,
            placeholder_layers,
            1,
        );
        // Zero-initialize all placeholder layers so an accidental sample reads transparent black.
        let zeros = vec![0u8; (placeholder_layers as usize) * 4];
        queue.write_texture(
            wgpu::TexelCopyTextureInfo {
                texture: &texture,
                mip_level: 0,
                origin: wgpu::Origin3d::ZERO,
                aspect: wgpu::TextureAspect::All,
            },
            &zeros,
            wgpu::TexelCopyBufferLayout {
                offset: 0,
                bytes_per_row: Some(4),
                rows_per_image: Some(1),
            },
            wgpu::Extent3d {
                width: 1,
                height: 1,
                depth_or_array_layers: placeholder_layers,
            },
        );
        let sampler = device.create_sampler(&wgpu::SamplerDescriptor {
            label: Some("sparse emoji sampler"),
            address_mode_u: wgpu::AddressMode::ClampToEdge,
            address_mode_v: wgpu::AddressMode::ClampToEdge,
            mag_filter: wgpu::FilterMode::Linear,
            min_filter: wgpu::FilterMode::Linear,
            mipmap_filter: wgpu::MipmapFilterMode::Linear,
            ..Default::default()
        });
        let grid = SparseEmojiGrid::empty();
        let params = grid.to_params();
        let params_buffer = device.create_buffer_init(&wgpu::util::BufferInitDescriptor {
            label: Some("sparse emoji params"),
            contents: bytemuck::bytes_of(&params),
            usage: wgpu::BufferUsages::UNIFORM | wgpu::BufferUsages::COPY_DST,
        });
        Self {
            texture,
            view,
            sampler,
            params,
            params_buffer,
            grid,
            revision: 0,
        }
    }

    /// Synchronize any newly decoded cells from `source` onto the GPU.
    ///
    /// Lock-free fast path when `source.revision() == self.revision()`.
    /// Returns `true` if the backing `D2Array` texture/view was recreated after growing
    /// (signaling the caller to rebuild any bind group referencing [`Self::view`]).
    pub fn sync(
        &mut self,
        device: &wgpu::Device,
        queue: &wgpu::Queue,
        source: &SparseEmojiSource,
    ) -> bool {
        if source.revision() == self.revision {
            return false;
        }
        let (mut pending, total_cells, rev) = source.drain_pending_with_meta();
        if pending.is_empty() {
            self.revision = rev;
            return false;
        }

        let (cell_w, cell_h) = source.cell_dims();
        let target = SparseEmojiGrid::required(cell_w, cell_h, total_cells);
        let mut rebound = false;

        if target.cols > self.grid.cols
            || target.rows > self.grid.rows
            || target.layers > self.grid.layers
        {
            let (new_w, new_h) = target.layer_dims();
            let (new_tex, new_view) = create_d2_array_texture(
                device,
                "sparse emoji atlas",
                new_w,
                new_h,
                target.layers,
                target.mip_levels,
            );
            if !self.grid.is_empty() {
                let (old_w, old_h) = self.grid.layer_dims();
                let mut encoder = device.create_command_encoder(&wgpu::CommandEncoderDescriptor {
                    label: Some("sparse emoji grow copy"),
                });
                for mip in 0..self.grid.mip_levels {
                    encoder.copy_texture_to_texture(
                        wgpu::TexelCopyTextureInfo {
                            texture: &self.texture,
                            mip_level: mip,
                            origin: wgpu::Origin3d::ZERO,
                            aspect: wgpu::TextureAspect::All,
                        },
                        wgpu::TexelCopyTextureInfo {
                            texture: &new_tex,
                            mip_level: mip,
                            origin: wgpu::Origin3d::ZERO,
                            aspect: wgpu::TextureAspect::All,
                        },
                        wgpu::Extent3d {
                            width: old_w >> mip,
                            height: old_h >> mip,
                            depth_or_array_layers: self.grid.layers,
                        },
                    );
                }
                queue.submit([encoder.finish()]);
            }
            self.texture = new_tex;
            self.view = new_view;
            self.grid = target;
            self.params = target.to_params();
            queue.write_buffer(&self.params_buffer, 0, bytemuck::bytes_of(&self.params));
            log::info!(
                "sparse emoji texture: {}x{}x{} ({}x{} px, {} mips, {:.2} MiB; {} cell(s) allocated)",
                self.grid.cols,
                self.grid.rows,
                self.grid.layers,
                new_w,
                new_h,
                self.grid.mip_levels,
                self.grid.gpu_bytes() as f64 / (1 << 20) as f64,
                total_cells,
            );
            rebound = true;
        }

        if pending.len() <= BULK_UPLOAD_THRESHOLD {
            for cell in &mut pending {
                let Some((layer, col, row)) = self.grid.cell_coords(cell.sparse_idx) else {
                    log::warn!(
                        "sparse emoji: cell {} out of bounds for grid {}x{}x{}",
                        cell.sparse_idx,
                        self.grid.cols,
                        self.grid.rows,
                        self.grid.layers,
                    );
                    cell.mips = Vec::new();
                    continue;
                };
                self.write_single_cell(queue, layer, col, row, cell);
                cell.mips = Vec::new();
            }
        } else {
            let rects = plan_cell_upload_rects(self.grid, &pending);
            let mut scratch: Vec<u8> = Vec::new();
            for rect in rects {
                if rect.cells.len() == 1 {
                    let (col, row, idx) = rect.cells[0];
                    self.write_single_cell(queue, rect.layer, col, row, &pending[idx]);
                    pending[idx].mips = Vec::new();
                    continue;
                }
                let span_cols = rect.col_end - rect.col_start;
                let span_rows = rect.row_end - rect.row_start;
                let mip_count = pending[rect.cells[0].2].mips.len();
                for mip_idx in 0..mip_count {
                    let first_mip = &pending[rect.cells[0].2].mips[mip_idx];
                    let cw = first_mip.width;
                    let ch = first_mip.height;
                    let rect_w = span_cols * cw;
                    let rect_h = span_rows * ch;
                    let dst_row_bytes = (rect_w * 4) as usize;
                    let cell_row_bytes = (cw * 4) as usize;
                    let total_bytes = dst_row_bytes * (rect_h as usize);
                    scratch.resize(total_bytes, 0);

                    for &(col, row, idx) in &rect.cells {
                        let mip = &pending[idx].mips[mip_idx];
                        let lc = (col - rect.col_start) as usize;
                        let lr = (row - rect.row_start) as usize;
                        let x_off = lc * cell_row_bytes;
                        let y_base = lr * (ch as usize);
                        for py in 0..(ch as usize) {
                            let src_start = py * cell_row_bytes;
                            let dst_start = (y_base + py) * dst_row_bytes + x_off;
                            scratch[dst_start..dst_start + cell_row_bytes]
                                .copy_from_slice(&mip.rgba[src_start..src_start + cell_row_bytes]);
                        }
                    }

                    queue.write_texture(
                        wgpu::TexelCopyTextureInfo {
                            texture: &self.texture,
                            mip_level: mip_idx as u32,
                            origin: wgpu::Origin3d {
                                x: rect.col_start * cw,
                                y: rect.row_start * ch,
                                z: rect.layer,
                            },
                            aspect: wgpu::TextureAspect::All,
                        },
                        &scratch[..total_bytes],
                        wgpu::TexelCopyBufferLayout {
                            offset: 0,
                            bytes_per_row: Some(rect_w * 4),
                            rows_per_image: Some(rect_h),
                        },
                        wgpu::Extent3d {
                            width: rect_w,
                            height: rect_h,
                            depth_or_array_layers: 1,
                        },
                    );
                }
                // Release decoded CPU mip buffers immediately after each uploaded rect so bulk
                // sync does not hold all layers in RAM concurrently with GPU staging buffers.
                for &(_, _, idx) in &rect.cells {
                    pending[idx].mips = Vec::new();
                }
            }
        }

        self.revision = rev;
        rebound
    }

    fn write_single_cell(
        &self,
        queue: &wgpu::Queue,
        layer: u32,
        col: u32,
        row: u32,
        cell: &PendingEmojiCell,
    ) {
        for (mip_idx, mip) in cell.mips.iter().enumerate() {
            queue.write_texture(
                wgpu::TexelCopyTextureInfo {
                    texture: &self.texture,
                    mip_level: mip_idx as u32,
                    origin: wgpu::Origin3d {
                        x: col * mip.width,
                        y: row * mip.height,
                        z: layer,
                    },
                    aspect: wgpu::TextureAspect::All,
                },
                &mip.rgba,
                wgpu::TexelCopyBufferLayout {
                    offset: 0,
                    bytes_per_row: Some(mip.width * 4),
                    rows_per_image: Some(mip.height),
                },
                wgpu::Extent3d {
                    width: mip.width,
                    height: mip.height,
                    depth_or_array_layers: 1,
                },
            );
        }
    }

    /// `D2Array` view over the active sparse emoji texture (changes only when [`Self::sync`]
    /// returns `true`).
    #[inline]
    pub fn view(&self) -> &wgpu::TextureView {
        &self.view
    }

    /// Underlying `wgpu::Texture`.
    #[inline]
    pub fn texture(&self) -> &wgpu::Texture {
        &self.texture
    }

    /// Linear + trilinear clamping sampler suitable for premul-mipped straight-alpha emoji.
    #[inline]
    pub fn sampler(&self) -> &wgpu::Sampler {
        &self.sampler
    }

    /// Current CPU-side [`EmojiAtlasParams`] matching [`Self::params_buffer`].
    #[inline]
    pub fn params(&self) -> EmojiAtlasParams {
        self.params
    }

    /// 32-byte uniform buffer carrying [`EmojiAtlasParams`].
    #[inline]
    pub fn params_buffer(&self) -> &wgpu::Buffer {
        &self.params_buffer
    }

    /// Last [`SparseEmojiSource::revision`] synchronized to the GPU.
    #[inline]
    pub fn revision(&self) -> u64 {
        self.revision
    }

    /// Live texture grid geometry.
    #[inline]
    pub fn grid(&self) -> SparseEmojiGrid {
        self.grid
    }

    /// Allocated GPU texture bytes across all allocated array layers and mip levels.
    #[inline]
    pub fn gpu_bytes(&self) -> u64 {
        let logical_layers = u64::from(self.grid.layers.max(1));
        let alloc_layers = u64::from(self.texture.depth_or_array_layers());
        self.grid.gpu_bytes() / logical_layers * alloc_layers
    }
}

#[cfg(test)]
mod tests {
    use glyph_font::EmojiSource;

    use super::*;

    #[test]
    fn batched_sparse_emoji_texture_sync_matches_single_cell_upload_bit_for_bit() {
        let _gpu = crate::gpu::test_device::section();
        use std::future::Future;
        use std::pin::pin;
        use std::task::{Context, Poll, Waker};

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

        let instance = wgpu::Instance::default();
        let Ok(adapter) = block_on(instance.request_adapter(&wgpu::RequestAdapterOptions {
            power_preference: wgpu::PowerPreference::LowPower,
            compatible_surface: None,
            force_fallback_adapter: false,
            ..Default::default()
        })) else {
            return;
        };
        let Ok((device, queue)) = block_on(adapter.request_device(&wgpu::DeviceDescriptor {
            label: Some("sparse_emoji batch parity test"),
            required_features: wgpu::Features::empty(),
            required_limits: wgpu::Limits::downlevel_defaults().using_resolution(adapter.limits()),
            ..Default::default()
        })) else {
            return;
        };

        // Pick 70 distinct emoji keys from emoji-sheet.bin (spans layer 0 full 8x8 + layer 1 partial row).
        let src_ref = SparseEmojiSource::open_default().expect("open emoji-sheet.bin");
        let keys: Vec<String> = src_ref
            .index()
            .codepoints()
            .iter()
            .filter_map(|&(cp, _)| char::from_u32(cp).map(|c| c.to_string()))
            .take(70)
            .collect();
        assert_eq!(keys.len(), 70);
        let key_refs: Vec<&str> = keys.iter().map(String::as_str).collect();

        // Texture A: upload 1 cell at a time (exercises single-cell write_texture path).
        let src_single = SparseEmojiSource::open_default().expect("open emoji-sheet.bin");
        let mut tex_single = SparseEmojiTexture::new(&device, &queue);
        for &k in &key_refs {
            let _ = src_single.cell_for(k);
            let _ = tex_single.sync(&device, &queue, &src_single);
        }

        // Texture B: parallel predecode + bulk batched sync (exercises 2D rect staging path).
        let src_batch = SparseEmojiSource::open_default().expect("open emoji-sheet.bin");
        let mut tex_batch = SparseEmojiTexture::new(&device, &queue);
        src_batch.predecode_cells(&key_refs);
        let _ = tex_batch.sync(&device, &queue, &src_batch);

        assert_eq!(tex_single.grid(), tex_batch.grid());
        let grid = tex_batch.grid();
        let (lw, lh) = grid.layer_dims();

        // Read back every layer and every mip level of both textures and verify 100% byte equality.
        let readback_mip = |tex: &wgpu::Texture, layer: u32, mip: u32| -> Vec<u8> {
            let mw = (lw >> mip).max(1);
            let mh = (lh >> mip).max(1);
            let unpadded = mw * 4;
            let padded = unpadded.div_ceil(256) * 256;
            let buf = device.create_buffer(&wgpu::BufferDescriptor {
                label: Some("emoji parity readback"),
                size: u64::from(padded * mh),
                usage: wgpu::BufferUsages::COPY_DST | wgpu::BufferUsages::MAP_READ,
                mapped_at_creation: false,
            });
            let mut enc = device.create_command_encoder(&Default::default());
            enc.copy_texture_to_buffer(
                wgpu::TexelCopyTextureInfo {
                    texture: tex,
                    mip_level: mip,
                    origin: wgpu::Origin3d {
                        x: 0,
                        y: 0,
                        z: layer,
                    },
                    aspect: wgpu::TextureAspect::All,
                },
                wgpu::TexelCopyBufferInfo {
                    buffer: &buf,
                    layout: wgpu::TexelCopyBufferLayout {
                        offset: 0,
                        bytes_per_row: Some(padded),
                        rows_per_image: Some(mh),
                    },
                },
                wgpu::Extent3d {
                    width: mw,
                    height: mh,
                    depth_or_array_layers: 1,
                },
            );
            queue.submit([enc.finish()]);
            let slice = buf.slice(..);
            let (tx, rx) = std::sync::mpsc::channel();
            slice.map_async(wgpu::MapMode::Read, move |r| {
                let _ = tx.send(r);
            });
            let _ = device.poll(wgpu::PollType::wait_indefinitely());
            rx.recv().expect("map recv").expect("map ok");
            let mapped = slice.get_mapped_range().expect("readback range mapped");
            let mut out = Vec::with_capacity((unpadded * mh) as usize);
            for row in 0..mh {
                let start = (row * padded) as usize;
                out.extend_from_slice(&mapped[start..start + unpadded as usize]);
            }
            drop(mapped);
            buf.unmap();
            out
        };

        for layer in 0..grid.layers {
            for mip in 0..grid.mip_levels {
                let a = readback_mip(tex_single.texture(), layer, mip);
                let b = readback_mip(tex_batch.texture(), layer, mip);
                assert_eq!(a, b, "batched upload mismatch at layer {layer}, mip {mip}");
            }
        }
    }
}
