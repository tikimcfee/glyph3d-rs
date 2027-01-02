//! Sender-side dirty-region tracking, token-bucket pacing, and [`TileBatchSender`] flow control.

use std::collections::HashMap;
use std::time::{Duration, Instant};

use crate::surface::{ColorSpace, PixelFormat};

use super::codec::encode_tile_rect;
use super::protocol::{
    RemotePacket, TileBatch, DEFAULT_PACE_BURST, FULL_FRAME_AREA_THRESHOLD_PCT,
    MAX_ACCUMULATED_DIRTY_RECTS, MAX_PACE_HZ, MAX_SCALE_FP8, MIN_PACE_HZ, MIN_SCALE_FP8,
};

/// Physical pixel rectangle for sender-side dirty-region tracking.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct DirtyRect {
    pub x: u16,
    pub y: u16,
    pub w: u16,
    pub h: u16,
}

impl DirtyRect {
    #[must_use]
    pub const fn new(x: u16, y: u16, w: u16, h: u16) -> Self {
        Self { x, y, w, h }
    }

    #[must_use]
    pub const fn right(self) -> u32 {
        self.x as u32 + self.w as u32
    }

    #[must_use]
    pub const fn bottom(self) -> u32 {
        self.y as u32 + self.h as u32
    }

    #[must_use]
    pub const fn area(self) -> u64 {
        (self.w as u64) * (self.h as u64)
    }

    #[must_use]
    pub const fn contains(self, other: Self) -> bool {
        other.x >= self.x
            && other.y >= self.y
            && other.right() <= self.right()
            && other.bottom() <= self.bottom()
    }

    #[must_use]
    pub const fn overlaps(self, other: Self) -> bool {
        (self.x as u32) < other.right()
            && (other.x as u32) < self.right()
            && (self.y as u32) < other.bottom()
            && (other.y as u32) < self.bottom()
    }

    #[must_use]
    pub const fn edge_mergeable(self, other: Self) -> bool {
        let same_x = self.x == other.x && self.w == other.w;
        let touch_y = self.bottom() == other.y as u32 || other.bottom() == self.y as u32;
        let same_y = self.y == other.y && self.h == other.h;
        let touch_x = self.right() == other.x as u32 || other.right() == self.x as u32;
        (same_x && touch_y) || (same_y && touch_x)
    }

    #[must_use]
    pub fn union(self, other: Self) -> Self {
        let x0 = self.x.min(other.x);
        let y0 = self.y.min(other.y);
        let x1 = self.right().max(other.right());
        let y1 = self.bottom().max(other.bottom());
        Self {
            x: x0,
            y: y0,
            w: (x1 - x0 as u32) as u16,
            h: (y1 - y0 as u32) as u16,
        }
    }

    #[must_use]
    pub fn clamp_to(self, surface_w: u16, surface_h: u16) -> Option<Self> {
        if self.w == 0 || self.h == 0 || self.x >= surface_w || self.y >= surface_h {
            return None;
        }
        let x1 = self.right().min(u32::from(surface_w));
        let y1 = self.bottom().min(u32::from(surface_h));
        let w = x1.saturating_sub(u32::from(self.x)) as u16;
        let h = y1.saturating_sub(u32::from(self.y)) as u16;
        (w > 0 && h > 0).then_some(Self {
            x: self.x,
            y: self.y,
            w,
            h,
        })
    }
}

/// RFB-style sender dirty-region accumulator:
/// - Tracks coordinates only (zero pixel copies while the sliding window is full).
/// - Keeps disjoint dirty rects pairwise non-overlapping, coalescing overlapping / edge-aligned
///   rects into their bounding union so no dirty pixel is ever lost.
/// - Collapses automatically to a single `FULL_FRAME` rect whenever accumulated count exceeds
///   [`MAX_ACCUMULATED_DIRTY_RECTS`] (`> 64`) or covered area exceeds
///   [`FULL_FRAME_AREA_THRESHOLD_PCT`] (`> 60%`) of the surface.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DirtyRectAccumulator {
    surface_w: u16,
    surface_h: u16,
    rects: Vec<DirtyRect>,
    full_frame: bool,
}

impl DirtyRectAccumulator {
    #[must_use]
    pub fn new(surface_w: u16, surface_h: u16) -> Self {
        Self {
            surface_w,
            surface_h,
            rects: Vec::new(),
            full_frame: false,
        }
    }

    #[must_use]
    pub const fn surface_size(&self) -> (u16, u16) {
        (self.surface_w, self.surface_h)
    }

    #[must_use]
    pub fn is_empty(&self) -> bool {
        !self.full_frame && self.rects.is_empty()
    }

    #[must_use]
    pub const fn is_full_frame(&self) -> bool {
        self.full_frame
    }

    #[must_use]
    pub fn rect_count(&self) -> usize {
        if self.full_frame {
            usize::from(self.surface_w > 0 && self.surface_h > 0)
        } else {
            self.rects.len()
        }
    }

    pub fn mark_full(&mut self) {
        if self.surface_w > 0 && self.surface_h > 0 {
            self.full_frame = true;
            self.rects.clear();
        }
    }

    pub fn resize(&mut self, surface_w: u16, surface_h: u16) {
        self.surface_w = surface_w;
        self.surface_h = surface_h;
        self.rects.clear();
        self.full_frame = surface_w > 0 && surface_h > 0;
    }

    pub fn clear(&mut self) {
        self.rects.clear();
        self.full_frame = false;
    }

    /// Accumulate one dirty rectangle into the pending dirty region.
    pub fn push(&mut self, rect: DirtyRect) {
        let Some(mut candidate) = rect.clamp_to(self.surface_w, self.surface_h) else {
            return;
        };
        if self.full_frame {
            return;
        }
        let full = DirtyRect::new(0, 0, self.surface_w, self.surface_h);
        if candidate == full {
            self.mark_full();
            return;
        }
        if self
            .rects
            .iter()
            .any(|existing| existing.contains(candidate))
        {
            return;
        }

        // Iteratively absorb any contained, overlapping, or edge-aligned adjacent rects so the
        // stored list stays strictly pairwise disjoint and exact area is simply the sum of areas.
        loop {
            let mut merged = false;
            let mut i = 0;
            while i < self.rects.len() {
                let existing = self.rects[i];
                if candidate.contains(existing) {
                    self.rects.swap_remove(i);
                    continue;
                }
                if candidate.overlaps(existing) || candidate.edge_mergeable(existing) {
                    candidate = candidate.union(existing);
                    self.rects.swap_remove(i);
                    merged = true;
                    continue;
                }
                i += 1;
            }
            if !merged {
                break;
            }
        }

        if candidate == full {
            self.mark_full();
            return;
        }
        self.rects.push(candidate);

        let surface_area = u64::from(self.surface_w) * u64::from(self.surface_h);
        let dirty_area: u64 = self.rects.iter().map(|r| r.area()).sum();
        if self.rects.len() > MAX_ACCUMULATED_DIRTY_RECTS
            || dirty_area.saturating_mul(100)
                > surface_area.saturating_mul(FULL_FRAME_AREA_THRESHOLD_PCT)
        {
            self.mark_full();
        }
    }

    /// Take the accumulated dirty region as `(full_frame, rects)`, clearing the accumulator.
    ///
    /// Returns `None` when nothing is dirty (`0 bps` idle).
    pub fn take(&mut self) -> Option<(bool, Vec<DirtyRect>)> {
        if self.is_empty() {
            return None;
        }
        if self.full_frame {
            self.full_frame = false;
            self.rects.clear();
            return Some((
                true,
                vec![DirtyRect::new(0, 0, self.surface_w, self.surface_h)],
            ));
        }
        let mut rects = std::mem::take(&mut self.rects);
        rects.sort_unstable_by_key(|r| (r.y, r.x));
        Some((false, rects))
    }
}

/// Leading-edge token bucket matching `g3d-termd 1.15`'s `PaceBucket`:
/// starts full (`burst = 2.0`) so the first update after idle emits with 0 ms delay,
/// refills continuously at `hz`, and pauses completely when `hz == 0`.
#[derive(Clone, Debug)]
pub struct PaceBucket {
    hz: u16,
    burst: f64,
    tokens: f64,
    last_refill: Instant,
}

impl PaceBucket {
    #[must_use]
    pub fn new(hz: u16, now: Instant) -> Self {
        let clamped = if hz == 0 {
            0
        } else {
            hz.clamp(MIN_PACE_HZ, MAX_PACE_HZ)
        };
        Self {
            hz: clamped,
            burst: DEFAULT_PACE_BURST,
            tokens: DEFAULT_PACE_BURST,
            last_refill: now,
        }
    }

    #[must_use]
    pub const fn hz(&self) -> u16 {
        self.hz
    }

    pub fn refill(&mut self, now: Instant) {
        if now <= self.last_refill {
            return;
        }
        let dt = now.duration_since(self.last_refill).as_secs_f64();
        self.last_refill = now;
        if self.hz > 0 {
            self.tokens = (self.tokens + dt * f64::from(self.hz)).min(self.burst);
        }
    }

    pub fn set_hz(&mut self, hz: u16, now: Instant) {
        self.refill(now);
        self.hz = if hz == 0 {
            0
        } else {
            hz.clamp(MIN_PACE_HZ, MAX_PACE_HZ)
        };
    }

    #[must_use]
    pub fn has_token(&mut self, now: Instant) -> bool {
        self.refill(now);
        self.hz > 0 && self.tokens >= 1.0
    }

    pub fn try_consume(&mut self, now: Instant) -> bool {
        if !self.has_token(now) {
            return false;
        }
        self.tokens -= 1.0;
        true
    }

    #[must_use]
    pub fn time_until_token(&mut self, now: Instant) -> Option<Duration> {
        self.refill(now);
        if self.hz == 0 {
            return None;
        }
        if self.tokens >= 1.0 {
            return Some(Duration::ZERO);
        }
        let needed = (1.0 - self.tokens) / f64::from(self.hz);
        Some(Duration::from_secs_f64(needed.max(0.0)))
    }
}

/// Wrap-safe sliding in-flight batch sequence window owned by [`TileBatchSender`].
#[derive(Clone, Copy, Debug)]
struct SlidingWindow {
    inflight_window: u16,
    batch_seq: u32,
    last_acked_batch_seq: u32,
}

impl SlidingWindow {
    fn new(inflight_window: u16) -> Self {
        Self {
            inflight_window: inflight_window.max(1),
            batch_seq: 0,
            last_acked_batch_seq: 0,
        }
    }

    const fn in_flight(&self) -> u32 {
        self.batch_seq.wrapping_sub(self.last_acked_batch_seq)
    }

    const fn available(&self) -> u16 {
        let inflight = self.in_flight();
        if inflight >= self.inflight_window as u32 {
            0
        } else {
            self.inflight_window - inflight as u16
        }
    }

    const fn has_capacity(&self) -> bool {
        self.in_flight() < self.inflight_window as u32
    }

    /// Apply a cumulative `BatchAck` (with optional window update) using wrap-safe sequence
    /// bounds strictly within `(last_acked_batch_seq, batch_seq]`.
    fn on_ack(&mut self, last_batch_seq: u32, window: Option<u16>) {
        if let Some(w) = window {
            if w > 0 {
                self.inflight_window = w;
            }
        }
        // Wrap-safe sequence-number accounting: accept `last_batch_seq` only if it lies
        // strictly within `(last_acked_batch_seq, batch_seq]`. This both reclaims window
        // slots for batches superseded by a receiver-side `FULL_FRAME` and ignores stale
        // or out-of-range acks after `RequestFull` / `Visibility(true)`.
        let inflight = self.in_flight();
        if inflight > 0 {
            let advance = last_batch_seq.wrapping_sub(self.last_acked_batch_seq);
            if advance > 0 && advance <= inflight {
                self.last_acked_batch_seq = last_batch_seq;
            }
        }
    }

    /// Reset the window floor to `batch_seq` so a reveal or recovery `FULL_FRAME` can emit
    /// immediately while late acks for earlier batches are ignored.
    fn reset_floor(&mut self) {
        self.last_acked_batch_seq = self.batch_seq;
    }

    fn next_seq(&mut self) -> u32 {
        self.batch_seq = self.batch_seq.wrapping_add(1);
        self.batch_seq
    }
}

/// Active surface format, scale, generation, and configure-ack state owned by [`TileBatchSender`].
#[derive(Clone, Copy, Debug)]
struct SurfaceConfig {
    surface_gen: u32,
    pending_ack_configure: u64,
    scale_fp8: u16,
    format: PixelFormat,
    color_space: ColorSpace,
    premultiplied: bool,
}

impl SurfaceConfig {
    fn new(
        scale_fp8: u16,
        format: PixelFormat,
        color_space: ColorSpace,
        premultiplied: bool,
    ) -> Self {
        Self {
            surface_gen: 1,
            pending_ack_configure: 0,
            scale_fp8: scale_fp8.clamp(MIN_SCALE_FP8, MAX_SCALE_FP8),
            format,
            color_space,
            premultiplied,
        }
    }

    fn apply_reconfigure(
        &mut self,
        size_changed: bool,
        scale_fp8: u16,
        format: PixelFormat,
        color_space: ColorSpace,
        premultiplied: bool,
        ack_configure: u64,
    ) -> bool {
        let clamped_scale = scale_fp8.clamp(MIN_SCALE_FP8, MAX_SCALE_FP8);
        let changed = size_changed
            || self.scale_fp8 != clamped_scale
            || self.format != format
            || self.color_space != color_space
            || self.premultiplied != premultiplied;
        if changed {
            self.surface_gen = self.surface_gen.wrapping_add(1).max(1);
            self.scale_fp8 = clamped_scale;
            self.format = format;
            self.color_space = color_space;
            self.premultiplied = premultiplied;
        }
        if ack_configure != 0 {
            self.pending_ack_configure = ack_configure;
        }
        changed
    }
}

/// Per-overlay dirty-region and surface configuration sharing the parent stream's
/// [`SlidingWindow`] and [`PaceBucket`].
#[derive(Clone, Debug)]
struct OverlayLayerState {
    damage: DirtyRectAccumulator,
    surface: SurfaceConfig,
}

/// Sender-side RFB dirty-tile state machine combining [`DirtyRectAccumulator`], sliding in-flight
/// window (`W = 2..3` desktop, `W = 1` E-Ink), leading-edge [`PaceBucket`], visibility gating
/// (`0 bps` when hidden), multi-layer overlay tracking (`layer = 0` main pane, `layer != 0`
/// overlays sharing one `batch_seq` / `BatchAck` window), and `surface_gen` / `RequestFull`
/// recovery.
///
/// Sliding-window flow control derives strictly from
/// `in_flight = batch_seq.wrapping_sub(last_acked_batch_seq) < inflight_window`, so `FULL_FRAME`
/// superseding on the receiver never leaks window slots and stale `BatchAck` packets after
/// `RequestFull` / `Visibility(true)` never over-commit the window.
#[derive(Clone, Debug)]
pub struct TileBatchSender {
    damage: DirtyRectAccumulator,
    pace: PaceBucket,
    window: SlidingWindow,
    surface: SurfaceConfig,
    overlays: HashMap<u32, OverlayLayerState>,
    visible: bool,
    needs_full_on_reveal: bool,
}

impl TileBatchSender {
    #[expect(
        clippy::too_many_arguments,
        reason = "initial surface geometry, color format, and pacing knobs are distinct required fields"
    )]
    #[must_use]
    pub fn new(
        surface_w: u16,
        surface_h: u16,
        scale_fp8: u16,
        format: PixelFormat,
        color_space: ColorSpace,
        premultiplied: bool,
        inflight_window: u16,
        pace_hz: u16,
        now: Instant,
    ) -> Self {
        let mut damage = DirtyRectAccumulator::new(surface_w, surface_h);
        damage.mark_full();
        Self {
            damage,
            pace: PaceBucket::new(pace_hz, now),
            window: SlidingWindow::new(inflight_window),
            surface: SurfaceConfig::new(scale_fp8, format, color_space, premultiplied),
            overlays: HashMap::new(),
            visible: true,
            needs_full_on_reveal: false,
        }
    }

    /// Number of emitted batches not yet acknowledged by `BatchAck.last_batch_seq`.
    #[must_use]
    pub const fn in_flight(&self) -> u32 {
        self.window.in_flight()
    }

    /// Maximum batches permitted in flight simultaneously (`inflight_window`).
    #[must_use]
    pub const fn max_inflight(&self) -> u16 {
        self.window.inflight_window
    }

    /// Remaining open slots in the sliding in-flight window (`inflight_window - in_flight`).
    #[must_use]
    pub const fn available_window(&self) -> u16 {
        self.window.available()
    }

    #[must_use]
    pub const fn inflight_window(&self) -> u16 {
        self.window.inflight_window
    }

    #[must_use]
    pub const fn visible(&self) -> bool {
        self.visible
    }

    #[must_use]
    pub const fn surface_gen(&self) -> u32 {
        self.surface.surface_gen
    }

    #[must_use]
    pub const fn batch_seq(&self) -> u32 {
        self.window.batch_seq
    }

    #[must_use]
    pub const fn last_acked_batch_seq(&self) -> u32 {
        self.window.last_acked_batch_seq
    }

    #[must_use]
    pub fn damage(&self) -> &DirtyRectAccumulator {
        &self.damage
    }

    pub fn mark_dirty(&mut self, rect: DirtyRect) {
        self.damage.push(rect);
    }

    pub fn mark_full(&mut self) {
        self.damage.mark_full();
    }

    #[cfg(test)]
    pub(super) fn set_seq_for_test(&mut self, batch_seq: u32, last_acked_batch_seq: u32) {
        self.window.batch_seq = batch_seq;
        self.window.last_acked_batch_seq = last_acked_batch_seq;
    }

    /// Update backing geometry / scale / format, bumping `surface_gen` and marking a mandatory
    /// `FULL_FRAME`.
    #[expect(
        clippy::too_many_arguments,
        reason = "reconfigure updates all independent surface header fields atomically"
    )]
    pub fn reconfigure(
        &mut self,
        surface_w: u16,
        surface_h: u16,
        scale_fp8: u16,
        format: PixelFormat,
        color_space: ColorSpace,
        premultiplied: bool,
        ack_configure: u64,
    ) {
        let size_changed = self.damage.surface_size() != (surface_w, surface_h);
        if self.surface.apply_reconfigure(
            size_changed,
            scale_fp8,
            format,
            color_space,
            premultiplied,
            ack_configure,
        ) {
            self.damage.resize(surface_w, surface_h);
        }
    }

    /// Apply one incoming control packet from Stage (`BatchAck`, `Visibility`, `SetPace`,
    /// `RequestFull`, `Configure`).
    pub fn handle_control(&mut self, packet: &RemotePacket, now: Instant) {
        match packet {
            RemotePacket::BatchAck {
                last_batch_seq,
                window,
            } => self.window.on_ack(*last_batch_seq, *window),
            RemotePacket::Visibility { visible } => {
                if !*visible {
                    self.visible = false;
                    self.needs_full_on_reveal = true;
                } else if !self.visible {
                    self.visible = true;
                    self.window.reset_floor();
                    if self.needs_full_on_reveal {
                        self.damage.mark_full();
                        for ov in self.overlays.values_mut() {
                            ov.damage.mark_full();
                        }
                        self.needs_full_on_reveal = false;
                    }
                }
            }
            RemotePacket::SetPace { hz } => {
                self.pace.set_hz(*hz, now);
            }
            RemotePacket::RequestFull { .. } => {
                self.damage.mark_full();
                for ov in self.overlays.values_mut() {
                    ov.damage.mark_full();
                }
                self.window.reset_floor();
            }
            RemotePacket::Configure { serial, .. } if *serial != 0 => {
                self.surface.pending_ack_configure = *serial;
            }
            _ => {}
        }
    }

    /// Create or reconfigure a non-zero overlay layer (`layer != 0`) sharing this stream's
    /// sliding window and pacer. Returns `true` when the layer was newly created or its
    /// `surface_gen` bumped (meaning a `FULL_FRAME` is already queued).
    #[expect(
        clippy::too_many_arguments,
        reason = "mirrors reconfigure surface fields cleanly for overlay layers"
    )]
    pub fn layer_reconfigure(
        &mut self,
        layer: u32,
        surface_w: u16,
        surface_h: u16,
        scale_fp8: u16,
        format: PixelFormat,
        color_space: ColorSpace,
        premultiplied: bool,
    ) -> bool {
        if layer == 0 {
            let before = self.surface.surface_gen;
            self.reconfigure(
                surface_w,
                surface_h,
                scale_fp8,
                format,
                color_space,
                premultiplied,
                0,
            );
            return self.surface.surface_gen != before;
        }
        match self.overlays.get_mut(&layer) {
            Some(ov) => {
                let size_changed = ov.damage.surface_size() != (surface_w, surface_h);
                if ov.surface.apply_reconfigure(
                    size_changed,
                    scale_fp8,
                    format,
                    color_space,
                    premultiplied,
                    0,
                ) {
                    ov.damage.resize(surface_w, surface_h);
                    true
                } else {
                    false
                }
            }
            None => {
                let mut damage = DirtyRectAccumulator::new(surface_w, surface_h);
                damage.mark_full();
                self.overlays.insert(
                    layer,
                    OverlayLayerState {
                        damage,
                        surface: SurfaceConfig::new(scale_fp8, format, color_space, premultiplied),
                    },
                );
                true
            }
        }
    }

    /// Accumulate a dirty rectangle on overlay `layer` (`layer == 0` targets the main pane).
    pub fn layer_mark_dirty(&mut self, layer: u32, rect: DirtyRect) {
        if layer == 0 {
            self.damage.push(rect);
        } else if let Some(ov) = self.overlays.get_mut(&layer) {
            ov.damage.push(rect);
        }
    }

    /// Force a `FULL_FRAME` on overlay `layer` (`layer == 0` targets the main pane).
    pub fn layer_mark_full(&mut self, layer: u32) {
        if layer == 0 {
            self.damage.mark_full();
        } else if let Some(ov) = self.overlays.get_mut(&layer) {
            ov.damage.mark_full();
        }
    }

    /// Forget a closed overlay layer (`layer != 0`).
    pub fn layer_remove(&mut self, layer: u32) {
        if layer != 0 {
            self.overlays.remove(&layer);
        }
    }

    /// Whether `layer` currently has unsent damage (`layer == 0` targets the main pane).
    #[must_use]
    pub fn layer_has_damage(&self, layer: u32) -> bool {
        if layer == 0 {
            !self.damage.is_empty()
        } else {
            self.overlays
                .get(&layer)
                .is_some_and(|ov| !ov.damage.is_empty())
        }
    }

    /// Whether the main pane or any active overlay layer has unsent damage.
    #[must_use]
    pub fn any_damage(&self) -> bool {
        !self.damage.is_empty() || self.overlays.values().any(|ov| !ov.damage.is_empty())
    }

    #[must_use]
    pub fn can_emit(&mut self, now: Instant) -> bool {
        self.visible
            && !self.damage.is_empty()
            && self.window.has_capacity()
            && self.pace.has_token(now)
    }

    /// Snapshot current pixels for the accumulated dirty region on `layer == 0` (main pane) and
    /// emit one atomic [`TileBatch`] if
    /// `visible && !damage.is_empty() && in_flight() < inflight_window && pace.has_token(now)`.
    ///
    /// Returns `Ok(None)` when idle, hidden, sliding window is full, or paced (`0 bps`).
    pub fn emit_from_framebuffer(
        &mut self,
        framebuffer: &[u8],
        stride: usize,
        now: Instant,
    ) -> Result<Option<TileBatch>, String> {
        self.emit_layer_from_framebuffer(0, framebuffer, stride, now)
    }

    /// Snapshot current pixels for the accumulated dirty region on `layer` (`0` = main pane,
    /// non-zero = overlay id) and emit one atomic [`TileBatch`] sharing this stream's sliding
    /// window and pacer.
    pub fn emit_layer_from_framebuffer(
        &mut self,
        layer: u32,
        framebuffer: &[u8],
        stride: usize,
        now: Instant,
    ) -> Result<Option<TileBatch>, String> {
        if !self.visible || !self.window.has_capacity() {
            return Ok(None);
        }
        let (damage, surface) = if layer == 0 {
            (&mut self.damage, &mut self.surface)
        } else {
            let Some(ov) = self.overlays.get_mut(&layer) else {
                return Ok(None);
            };
            (&mut ov.damage, &mut ov.surface)
        };
        if damage.is_empty() {
            return Ok(None);
        }
        let (surface_w, surface_h) = damage.surface_size();
        let min_stride = usize::from(surface_w) * 4;
        if stride < min_stride {
            return Err(format!(
                "framebuffer stride {stride} below surface_w*4 = {min_stride}"
            ));
        }
        let needed = stride
            .checked_mul(usize::from(surface_h))
            .ok_or_else(|| "framebuffer byte size overflow".to_owned())?;
        if framebuffer.len() < needed {
            return Err(format!(
                "framebuffer length {} smaller than required {needed}",
                framebuffer.len()
            ));
        }
        if !self.pace.try_consume(now) {
            return Ok(None);
        }
        let Some((full_frame, dirty_rects)) = damage.take() else {
            return Ok(None);
        };

        let mut encoded_rects = Vec::with_capacity(dirty_rects.len());
        let mut scratch = Vec::new();
        for r in dirty_rects {
            let row_bytes = usize::from(r.w) * 4;
            let rect_len = row_bytes * usize::from(r.h);
            scratch.clear();
            scratch.reserve(rect_len);
            for row in 0..usize::from(r.h) {
                let src_y = usize::from(r.y) + row;
                let start = src_y * stride + usize::from(r.x) * 4;
                scratch.extend_from_slice(&framebuffer[start..start + row_bytes]);
            }
            encoded_rects.push(encode_tile_rect(r.x, r.y, r.w, r.h, &scratch)?);
        }

        let batch_seq = self.window.next_seq();
        let ack_configure = if layer == 0 {
            std::mem::take(&mut surface.pending_ack_configure)
        } else {
            0
        };
        Ok(Some(TileBatch {
            batch_seq,
            surface_gen: surface.surface_gen,
            layer,
            ack_configure,
            surface_w,
            surface_h,
            scale_fp8: surface.scale_fp8,
            format: surface.format,
            color_space: surface.color_space,
            full_frame,
            premultiplied: surface.premultiplied,
            rects: encoded_rects,
        }))
    }
}
