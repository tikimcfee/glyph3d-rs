//! `wgpu::Queue::on_submitted_work_done` retirement tracker (`GpuFenceToken`, `GpuFenceRetirer`)
//! shared across Wayland DMA-BUFs and [`glyph_media::SurfaceLease`] hardware video pools (`I12`).

use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use glyph_gpu::gpu::GpuContext;
pub use glyph_media::{SurfaceLease, SurfaceSlotPool};

/// Any GPU-sampled resource awaiting `wgpu::Queue::on_submitted_work_done` before release.
#[derive(Debug)]
pub enum GpuFenceToken {
    /// Nested Wayland DMA-BUF awaiting `WaylandCommand::BufferDone`.
    WaylandBuffer {
        surface: glyph_wayland::SurfaceKey,
        buffer_id: u32,
        commit_id: u64,
    },
    /// Generalized surface lease (`IOSurface`, `VideoToolbox`, Vulkan Video, or custom pool).
    Lease(SurfaceLease),
}

/// Queue-fence retirement tracker shared across Wayland DMA-BUFs and hardware media pools.
pub struct GpuFenceRetirer {
    pending: Vec<GpuFenceToken>,
    completed: Arc<Mutex<Vec<GpuFenceToken>>>,
    in_flight: Arc<AtomicUsize>,
}

impl Default for GpuFenceRetirer {
    fn default() -> Self {
        Self::new()
    }
}

impl GpuFenceRetirer {
    /// Create an empty retirement queue.
    #[must_use]
    pub fn new() -> Self {
        Self {
            pending: Vec::new(),
            completed: Arc::new(Mutex::new(Vec::new())),
            in_flight: Arc::new(AtomicUsize::new(0)),
        }
    }

    /// Queue one retired GPU token to be attached on the next [`Self::schedule`] call.
    pub fn push(&mut self, token: GpuFenceToken) {
        self.pending.push(token);
    }

    /// Queue multiple retired GPU tokens.
    pub fn extend(&mut self, tokens: impl IntoIterator<Item = GpuFenceToken>) {
        self.pending.extend(tokens);
    }

    /// Number of in-flight `on_submitted_work_done` callbacks awaiting `device.poll`.
    #[must_use]
    pub fn in_flight_count(&self) -> usize {
        self.in_flight.load(Ordering::Acquire)
    }

    /// Number of tokens waiting to be attached to a GPU fence.
    #[must_use]
    pub fn pending_count(&self) -> usize {
        self.pending.len()
    }

    /// Attach all pending retired tokens to `gpu.queue.on_submitted_work_done`, waking the host
    /// loop upon completion. When `gpu` is `None` (headless/no-GPU tests), releases `Lease`
    /// tokens immediately and returns any `WaylandBuffer` descriptors to forward at once.
    pub fn schedule(
        &mut self,
        gpu: Option<&GpuContext>,
        wake: Arc<dyn Fn() + Send + Sync>,
    ) -> Vec<(glyph_wayland::SurfaceKey, u32, u64)> {
        if self.pending.is_empty() {
            return Vec::new();
        }
        let batch = std::mem::take(&mut self.pending);
        if let Some(gpu) = gpu {
            let completed = Arc::clone(&self.completed);
            let in_flight = Arc::clone(&self.in_flight);
            in_flight.fetch_add(1, Ordering::AcqRel);
            gpu.queue.on_submitted_work_done(move || {
                if let Ok(mut q) = completed.lock() {
                    q.extend(batch);
                }
                in_flight.fetch_sub(1, Ordering::AcqRel);
                wake();
            });
            Vec::new()
        } else {
            drain_tokens_releasing_leases(batch)
        }
    }

    /// Poll completed GPU work non-blockingly, dropping finished [`SurfaceLease`] tokens (returning
    /// their pool slots) and returning any finished Wayland buffer releases.
    pub fn flush(
        &mut self,
        gpu: Option<&GpuContext>,
    ) -> (bool, Vec<(glyph_wayland::SurfaceKey, u32, u64)>) {
        if self.in_flight.load(Ordering::Acquire) > 0 {
            if let Some(gpu) = gpu {
                let _ = gpu.device.poll(wgpu::PollType::Poll);
            }
        }
        let ready = match self.completed.lock() {
            Ok(mut q) if !q.is_empty() => std::mem::take(&mut *q),
            _ => return (false, Vec::new()),
        };
        let wayland = drain_tokens_releasing_leases(ready);
        (true, wayland)
    }

    /// Block until every in-flight GPU work callback finishes (used on shutdown and in tests),
    /// then flush all completed tokens.
    pub fn wait_and_flush(
        &mut self,
        gpu: &GpuContext,
    ) -> (bool, Vec<(glyph_wayland::SurfaceKey, u32, u64)>) {
        if self.in_flight.load(Ordering::Acquire) > 0 {
            let _ = gpu.device.poll(wgpu::PollType::wait_indefinitely());
        }
        self.flush(Some(gpu))
    }
}

fn drain_tokens_releasing_leases(
    tokens: Vec<GpuFenceToken>,
) -> Vec<(glyph_wayland::SurfaceKey, u32, u64)> {
    let mut wayland = Vec::new();
    for token in tokens {
        match token {
            GpuFenceToken::WaylandBuffer {
                surface,
                buffer_id,
                commit_id,
            } => wayland.push((surface, buffer_id, commit_id)),
            GpuFenceToken::Lease(lease) => drop(lease),
        }
    }
    wayland
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::AtomicBool;

    use super::*;

    /// Proves that a retired surface pool slot is NOT returned to its pool while `on_submitted_work_done`
    /// has not yet fired, and IS returned cleanly once GPU submission completes and `flush` runs.
    #[test]
    fn gpu_fence_retirer_holds_surface_slot_until_submitted_work_done_fires() {
        let gpu = glyph_gpu::gpu::test_device::context();
        let pool = SurfaceSlotPool::new(vec![101u32, 102u32, 103u32]);
        assert_eq!(pool.capacity(), 3);
        assert_eq!(pool.free_count(), 3);
        assert_eq!(pool.leased_count(), 0);

        let (slot_idx, surf_id, lease0) = pool.acquire().expect("slot 0");
        assert_eq!((slot_idx, surf_id), (0, 101));
        assert_eq!(pool.free_count(), 2);
        assert_eq!(pool.leased_count(), 1);

        let tex = gpu.device.create_texture(&wgpu::TextureDescriptor {
            label: Some("fence-test-tex"),
            size: wgpu::Extent3d {
                width: 16,
                height: 16,
                depth_or_array_layers: 1,
            },
            mip_level_count: 1,
            sample_count: 1,
            dimension: wgpu::TextureDimension::D2,
            format: wgpu::TextureFormat::Rgba8Unorm,
            usage: wgpu::TextureUsages::RENDER_ATTACHMENT | wgpu::TextureUsages::COPY_DST,
            view_formats: &[],
        });
        let view = tex.create_view(&wgpu::TextureViewDescriptor::default());
        let mut enc = gpu
            .device
            .create_command_encoder(&wgpu::CommandEncoderDescriptor {
                label: Some("fence-test-enc"),
            });
        {
            let _rp = enc.begin_render_pass(&wgpu::RenderPassDescriptor {
                label: Some("fence-test-pass"),
                color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                    view: &view,
                    resolve_target: None,
                    ops: wgpu::Operations {
                        load: wgpu::LoadOp::Clear(wgpu::Color::GREEN),
                        store: wgpu::StoreOp::Store,
                    },
                    depth_slice: None,
                })],
                depth_stencil_attachment: None,
                timestamp_writes: None,
                occlusion_query_set: None,
                multiview_mask: None,
            });
        }
        gpu.queue.submit(Some(enc.finish()));

        let woken = Arc::new(AtomicBool::new(false));
        let woken_cb = Arc::clone(&woken);
        let wake: Arc<dyn Fn() + Send + Sync> = Arc::new(move || {
            woken_cb.store(true, Ordering::Release);
        });

        let mut retirer = GpuFenceRetirer::new();
        retirer.push(GpuFenceToken::Lease(lease0));

        assert_eq!(pool.free_count(), 2);
        assert_eq!(pool.leased_count(), 1);

        let immediate = retirer.schedule(Some(&gpu), wake);
        assert!(immediate.is_empty());

        let (early_flushed, early_wayland) = retirer.flush(None);
        assert!(
            !early_flushed,
            "flush(None) right after schedule must return false before GPU callback fires"
        );
        assert!(early_wayland.is_empty());
        assert_eq!(retirer.in_flight_count(), 1);
        assert_eq!(
            pool.free_count(),
            2,
            "slot 0 must NOT return to pool until GPU work completes AND flush drains it"
        );
        assert_eq!(pool.leased_count(), 1);

        let (flushed, wayland) = retirer.wait_and_flush(&gpu);
        assert!(flushed);
        assert!(wayland.is_empty());
        assert!(woken.load(Ordering::Acquire), "GPU fence must wake host");
        assert_eq!(retirer.in_flight_count(), 0);
        assert_eq!(
            pool.free_count(),
            3,
            "slot 0 must return to pool once on_submitted_work_done completes and flushes"
        );
        assert_eq!(pool.leased_count(), 0);
    }
}
