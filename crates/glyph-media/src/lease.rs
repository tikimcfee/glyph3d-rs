//! UI-free GPU surface lease and bounded slot pool (`SurfaceLease`, `SurfaceSlotPool`).
//!
//! Hardware video decoders (`VideoToolbox` `IOSurface` pools on macOS, Vulkan Video / NVDEC rings
//! on Linux) lend GPU-sampled surfaces to Stage and MUST NOT recycle a pool slot while a submitted
//! GPU render pass is still sampling it (`I12`). [`SurfaceLease`] carries a one-shot release
//! callback that fires strictly on drop (after `wgpu::Queue::on_submitted_work_done` in Stage).

use std::collections::VecDeque;
use std::fmt;
use std::sync::{Arc, Mutex};

/// One-shot RAII lease guarding a GPU-sampled external surface (e.g. a `VideoToolbox`
/// `CVPixelBuffer` / `IOSurface` slot or a DMA-BUF ring entry).
pub struct SurfaceLease {
    on_retired: Option<Box<dyn FnOnce() + Send + 'static>>,
}

impl SurfaceLease {
    /// Create a lease that invokes `on_retired` once when dropped.
    #[must_use]
    pub fn new(on_retired: impl FnOnce() + Send + 'static) -> Self {
        Self {
            on_retired: Some(Box::new(on_retired)),
        }
    }

    /// Create a no-op lease (for CPU-copied frames or tests without a backing pool).
    #[must_use]
    pub const fn noop() -> Self {
        Self { on_retired: None }
    }

    /// Explicitly release this lease now (identical to dropping it).
    pub fn release(mut self) {
        if let Some(cb) = self.on_retired.take() {
            cb();
        }
    }
}

impl Drop for SurfaceLease {
    fn drop(&mut self) {
        if let Some(cb) = self.on_retired.take() {
            cb();
        }
    }
}

impl fmt::Debug for SurfaceLease {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("SurfaceLease")
            .field("armed", &self.on_retired.is_some())
            .finish()
    }
}

/// Fixed-capacity surface slot pool (e.g. 3-slot `IOSurface` / `CVPixelBuffer` ring) whose slots
/// return to the free queue strictly when their paired [`SurfaceLease`] is dropped.
pub struct SurfaceSlotPool<T: Send + 'static> {
    inner: Arc<Mutex<SlotPoolInner<T>>>,
    capacity: usize,
}

struct SlotPoolInner<T> {
    free: VecDeque<(usize, T)>,
    leased: usize,
}

impl<T: Send + 'static> Clone for SurfaceSlotPool<T> {
    fn clone(&self) -> Self {
        Self {
            inner: Arc::clone(&self.inner),
            capacity: self.capacity,
        }
    }
}

impl<T: Send + 'static> SurfaceSlotPool<T> {
    /// Create a pool seeded with `items` (indexed `0..items.len()`).
    #[must_use]
    pub fn new(items: Vec<T>) -> Self {
        let capacity = items.len();
        let free = items.into_iter().enumerate().collect();
        Self {
            inner: Arc::new(Mutex::new(SlotPoolInner { free, leased: 0 })),
            capacity,
        }
    }

    /// Total number of slots managed by this pool.
    #[must_use]
    pub const fn capacity(&self) -> usize {
        self.capacity
    }

    /// Number of slots currently available to acquire.
    #[must_use]
    pub fn free_count(&self) -> usize {
        self.inner
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .free
            .len()
    }

    /// Number of slots currently leased (held by Stage or awaiting GPU fence completion).
    #[must_use]
    pub fn leased_count(&self) -> usize {
        self.inner.lock().unwrap_or_else(|e| e.into_inner()).leased
    }

    /// Acquire one free slot and pair it with a [`SurfaceLease`] that returns `(slot_idx, item)`
    /// back into the pool when dropped. Returns `None` if all slots are currently leased.
    pub fn acquire(&self) -> Option<(usize, T, SurfaceLease)>
    where
        T: Clone,
    {
        let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        let (idx, item) = guard.free.pop_front()?;
        guard.leased += 1;
        drop(guard);

        let ret_item = item.clone();
        let pool = Arc::clone(&self.inner);
        let lease = SurfaceLease::new(move || {
            let mut g = pool.lock().unwrap_or_else(|e| e.into_inner());
            g.leased = g.leased.saturating_sub(1);
            g.free.push_back((idx, ret_item));
        });
        Some((idx, item, lease))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn surface_slot_pool_exhausts_at_capacity_and_reclaims_on_lease_drop() {
        let pool = SurfaceSlotPool::new(vec![1u32, 2, 3]);
        let (_i0, _v0, l0) = pool.acquire().expect("0");
        let (_i1, _v1, l1) = pool.acquire().expect("1");
        let (_i2, _v2, l2) = pool.acquire().expect("2");
        assert!(pool.acquire().is_none(), "3-slot pool full");
        assert_eq!(pool.leased_count(), 3);
        drop(l1);
        assert_eq!(pool.free_count(), 1);
        assert_eq!(pool.leased_count(), 2);
        let (reclaimed_idx, reclaimed_val, l3) = pool.acquire().expect("reclaimed");
        assert_eq!((reclaimed_idx, reclaimed_val), (1, 2));
        drop((l0, l2, l3));
        assert_eq!(pool.free_count(), 3);
        assert_eq!(pool.leased_count(), 0);
    }
}
