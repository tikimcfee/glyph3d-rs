//! Inbound receiver event mailbox ([`RemoteEventQueue`]), prioritized outbound control/input
//! queue ([`OutboundState`] / [`OutboundChannel`]), and shared sans-IO outbound framing state
//! machine ([`OutboundTxFramer`]).

use std::collections::{HashMap, VecDeque};
use std::sync::{Condvar, Mutex};

use crate::pane::MAX_OVERLAYS_PER_PANE;
use crate::surface::{PixelBatch, SurfaceInput};

use super::protocol::{
    RemotePacket, RemoteStreamEvent, MAX_QUEUED_CONTROL_EVENTS, MAX_QUEUED_TILE_BATCHES,
    MAX_QUEUED_TILE_BYTES_DESKTOP, OUTBOUND_CONTROL_CAP, OUTBOUND_INPUT_CAP,
};
use super::wire::{write_packet_inner, WritePacketError};

enum QueuedRemote {
    Event(RemoteStreamEvent),
    BatchSlot(u32),
}

pub(super) enum PushBatchOutcome {
    Queued,
    DroppedAwaitingFull,
    OverflowRequestFull,
    /// Non-zero overlay layer exceeded [`MAX_OVERLAYS_PER_PANE`]: batch dropped without queuing,
    /// carrying its `batch_seq` so the endpoint still advances `BatchAck` cleanly.
    DroppedOverlayCap(u32),
}

#[derive(Default)]
struct LayerBatchQueue {
    pending_batches: VecDeque<PixelBatch>,
    queued_delta_bytes: usize,
    awaiting_full: bool,
}

pub(super) struct RemoteEventQueue {
    items: VecDeque<QueuedRemote>,
    layers: HashMap<u32, LayerBatchQueue>,
    /// Decoded pixel bytes belonging strictly to queued delta (non-`FULL_FRAME`) patches across
    /// all layers. Kept separate from each layer's `FULL_FRAME` baseline so large Retina full
    /// frames never trip the delta cap on the next small patch.
    total_delta_bytes: usize,
    max_queued_batches: usize,
    max_queued_bytes: usize,
    /// Highest `ack_configure` observed on `layer == 0` batches discarded during overflow or
    /// `awaiting_full`, preserved and re-attached to the next `layer == 0` `FULL_FRAME`.
    dropped_max_ack: Option<u64>,
}

impl Default for RemoteEventQueue {
    fn default() -> Self {
        Self {
            items: VecDeque::new(),
            layers: HashMap::new(),
            total_delta_bytes: 0,
            max_queued_batches: MAX_QUEUED_TILE_BATCHES,
            max_queued_bytes: MAX_QUEUED_TILE_BYTES_DESKTOP,
            dropped_max_ack: None,
        }
    }
}

fn batch_byte_len(batch: &PixelBatch) -> usize {
    batch.rects.iter().map(|r| r.data.len()).sum()
}

fn fold_max_ack(dst: &mut Option<u64>, incoming: Option<u64>) {
    if let Some(a) = incoming {
        *dst = Some(dst.map_or(a, |cur| cur.max(a)));
    }
}

impl RemoteEventQueue {
    /// Push a control event into the mailbox. When [`RemoteStreamEvent::OverlayRemoved`] purges
    /// un-drained batches for that layer, returns the highest purged `batch_seq` so the endpoint
    /// can emit a `BatchAck` and never stall a `inflight_window = 1` sender.
    pub(super) fn push_event(&mut self, ev: RemoteStreamEvent) -> Option<u32> {
        let mut purged_max_seq = None;
        if let RemoteStreamEvent::OverlayRemoved { id } = &ev {
            if let Some(removed) = self.layers.remove(id) {
                purged_max_seq = removed.pending_batches.back().map(|b| b.batch_seq);
                self.total_delta_bytes = self
                    .total_delta_bytes
                    .saturating_sub(removed.queued_delta_bytes);
            }
            self.items
                .retain(|item| !matches!(item, QueuedRemote::BatchSlot(l) if *l == *id));
        }
        if self.items.len() >= MAX_QUEUED_CONTROL_EVENTS {
            if let Some(pos) = self.items.iter().position(|i| {
                matches!(
                    i,
                    QueuedRemote::Event(
                        RemoteStreamEvent::Pong { .. }
                            | RemoteStreamEvent::Hello { .. }
                            | RemoteStreamEvent::CursorChanged(_)
                    )
                )
            }) {
                self.items.remove(pos);
            }
        }
        self.items.push_back(QueuedRemote::Event(ev));
        purged_max_seq
    }

    fn overlay_layer_count(&self) -> usize {
        self.layers.keys().filter(|&&l| l != 0).count()
    }

    /// Push a decoded [`PixelBatch`] scoped strictly to `batch.layer`:
    /// - Caps non-zero overlay layer entries to [`MAX_OVERLAYS_PER_PANE`].
    /// - A `FULL_FRAME` batch supersedes only older un-uploaded batches of the SAME layer
    ///   (preserving `max(ack_configure)` on `layer == 0`), never wiping sibling layers.
    /// - A patch batch never drops individual older delta rects: if the layer's pending count
    ///   exceeds `max_queued_batches` or total follow-up delta bytes exceed `max_queued_bytes`,
    ///   it clears that layer's queued batches, marks that layer `awaiting_full = true`, and asks
    ///   the caller to send `RequestFull`.
    pub(super) fn push_batch(&mut self, mut batch: PixelBatch) -> PushBatchOutcome {
        let layer = batch.layer;
        if layer != 0
            && !self.layers.contains_key(&layer)
            && self.overlay_layer_count() >= MAX_OVERLAYS_PER_PANE
        {
            return PushBatchOutcome::DroppedOverlayCap(batch.batch_seq);
        }
        let bytes = batch_byte_len(&batch);
        let layer_q = self.layers.entry(layer).or_default();

        if batch.full_frame {
            if layer == 0 {
                let mut max_ack = batch.ack_configure;
                fold_max_ack(&mut max_ack, self.dropped_max_ack.take());
                for old in layer_q.pending_batches.drain(..) {
                    fold_max_ack(&mut max_ack, old.ack_configure);
                }
                batch.ack_configure = max_ack;
            } else {
                layer_q.pending_batches.clear();
                batch.ack_configure = None;
            }
            self.total_delta_bytes = self
                .total_delta_bytes
                .saturating_sub(layer_q.queued_delta_bytes);
            layer_q.queued_delta_bytes = 0;
            layer_q.awaiting_full = false;
            self.items
                .retain(|item| !matches!(item, QueuedRemote::BatchSlot(l) if *l == layer));
            layer_q.pending_batches.push_back(batch);
            self.items.push_back(QueuedRemote::BatchSlot(layer));
            return PushBatchOutcome::Queued;
        }

        if layer_q.awaiting_full {
            if layer == 0 {
                fold_max_ack(&mut self.dropped_max_ack, batch.ack_configure);
            }
            return PushBatchOutcome::DroppedAwaitingFull;
        }

        if layer_q.pending_batches.len() >= self.max_queued_batches
            || (self.total_delta_bytes > 0
                && self.total_delta_bytes.saturating_add(bytes) > self.max_queued_bytes)
        {
            if layer == 0 {
                for old in layer_q.pending_batches.drain(..) {
                    fold_max_ack(&mut self.dropped_max_ack, old.ack_configure);
                }
                fold_max_ack(&mut self.dropped_max_ack, batch.ack_configure);
            } else {
                layer_q.pending_batches.clear();
            }
            self.total_delta_bytes = self
                .total_delta_bytes
                .saturating_sub(layer_q.queued_delta_bytes);
            layer_q.queued_delta_bytes = 0;
            layer_q.awaiting_full = true;
            self.items
                .retain(|item| !matches!(item, QueuedRemote::BatchSlot(l) if *l == layer));
            return PushBatchOutcome::OverflowRequestFull;
        }

        layer_q.queued_delta_bytes = layer_q.queued_delta_bytes.saturating_add(bytes);
        self.total_delta_bytes = self.total_delta_bytes.saturating_add(bytes);
        layer_q.pending_batches.push_back(batch);
        self.items.push_back(QueuedRemote::BatchSlot(layer));
        PushBatchOutcome::Queued
    }

    pub(super) fn pop_front(&mut self) -> Option<RemoteStreamEvent> {
        while let Some(item) = self.items.pop_front() {
            match item {
                QueuedRemote::Event(ev) => return Some(ev),
                QueuedRemote::BatchSlot(layer) => {
                    if let Some(layer_q) = self.layers.get_mut(&layer) {
                        if let Some(batch) = layer_q.pending_batches.pop_front() {
                            if !batch.full_frame {
                                let b = batch_byte_len(&batch);
                                layer_q.queued_delta_bytes =
                                    layer_q.queued_delta_bytes.saturating_sub(b);
                                self.total_delta_bytes = self.total_delta_bytes.saturating_sub(b);
                            }
                            if layer != 0
                                && layer_q.pending_batches.is_empty()
                                && !layer_q.awaiting_full
                            {
                                self.layers.remove(&layer);
                            }
                            return Some(RemoteStreamEvent::Batch(batch));
                        }
                    }
                }
            }
        }
        None
    }

    pub(super) fn drain(&mut self) -> Vec<RemoteStreamEvent> {
        let mut out = Vec::with_capacity(self.items.len());
        while let Some(ev) = self.pop_front() {
            out.push(ev);
        }
        out
    }
}

/// Priority, coalescing, bounded-control outbound queue:
/// - `BatchAck` coalesces atomically in `pending_batch_ack` (always keeping the newest
///   `last_batch_seq` and any window update; never droppable, always drained first).
/// - Control messages (`Configure`, `Visibility`, `Focus`, `SetPace`, `RequestFull`, `Hello`, `Ping`,
///   `Pong`) live in a bounded FIFO queue (`OUTBOUND_CONTROL_CAP`, with latest-wins `Pong`
///   coalescing) drained before input.
/// - `Input` events live in a bounded queue (`OUTBOUND_INPUT_CAP`) that coalesces consecutive
///   `PointerMotion` events in place and evicts old `PointerMotion` before dropping discrete
///   input, never affecting `BatchAck` or control packets.
/// - `Close` sets `close_requested` and drains last after queued packets are flushed.
#[derive(Default)]
pub(super) struct OutboundState {
    pending_batch_ack: Option<(u32, Option<u16>)>,
    control: VecDeque<RemotePacket>,
    input: VecDeque<SurfaceInput>,
    close_requested: bool,
    closed: bool,
}

impl OutboundState {
    pub(super) fn push(&mut self, packet: RemotePacket) -> bool {
        match packet {
            RemotePacket::BatchAck {
                last_batch_seq,
                window,
            } => {
                if self.closed || self.close_requested {
                    return false;
                }
                let (next_seq, prev_window) = match self.pending_batch_ack {
                    Some((prev_seq, prev_win)) => {
                        // Advance monotonically (wrap-safe) so an older main-pane upload ack never
                        // overwrites a newer overlay-purge ack still pending flush.
                        let seq = if last_batch_seq.wrapping_sub(prev_seq) < 0x8000_0000 {
                            last_batch_seq
                        } else {
                            prev_seq
                        };
                        (seq, prev_win)
                    }
                    None => (last_batch_seq, None),
                };
                self.pending_batch_ack = Some((next_seq, window.or(prev_window)));
                true
            }
            RemotePacket::Input { event } => self.push_input(event),
            RemotePacket::Close => {
                if self.closed {
                    return false;
                }
                self.close_requested = true;
                true
            }
            RemotePacket::Pong { nonce } => self.push_pong(nonce),
            other => self.push_control(other),
        }
    }

    fn push_input(&mut self, event: SurfaceInput) -> bool {
        if self.closed || self.close_requested {
            return false;
        }
        if matches!(event, SurfaceInput::PointerMotion { .. }) {
            if let Some(last) = self.input.back_mut() {
                if matches!(last, SurfaceInput::PointerMotion { .. }) {
                    *last = event;
                    return true;
                }
            }
        }
        if self.input.len() >= OUTBOUND_INPUT_CAP {
            self.evict_input_slot();
        }
        self.input.push_back(event);
        true
    }

    fn evict_input_slot(&mut self) {
        // Never evict a queued key/button release while any non-release event can be
        // dropped instead; otherwise a backpressured burst can drop the release for an
        // already-sent press and permanently latch that key on the remote peer.
        let evict = self
            .input
            .iter()
            .position(|ev| matches!(ev, SurfaceInput::PointerMotion { .. }))
            .or_else(|| {
                self.input.iter().position(|ev| {
                    matches!(
                        ev,
                        SurfaceInput::Scroll { .. } | SurfaceInput::Key { repeat: true, .. }
                    )
                })
            })
            .or_else(|| {
                self.input.iter().position(|ev| {
                    !matches!(
                        ev,
                        SurfaceInput::Key { pressed: false, .. }
                            | SurfaceInput::PointerButton { pressed: false, .. }
                    )
                })
            });
        if let Some(pos) = evict {
            self.input.remove(pos);
        } else {
            self.input.pop_front();
        }
    }

    fn push_pong(&mut self, nonce: u64) -> bool {
        if self.closed || self.close_requested {
            return false;
        }
        // Coalesce pending Pongs while pushing the latest nonce at the back so Ping
        // barrier ordering behind earlier control packets is preserved and a Ping flood
        // under a stalled writer stays O(1).
        self.control
            .retain(|p| !matches!(p, RemotePacket::Pong { .. }));
        if self.control.len() >= OUTBOUND_CONTROL_CAP {
            if let Some(pos) = self
                .control
                .iter()
                .position(|p| matches!(p, RemotePacket::Ping { .. }))
            {
                self.control.remove(pos);
            } else {
                self.control.pop_front();
            }
        }
        self.control.push_back(RemotePacket::Pong { nonce });
        true
    }

    fn push_control(&mut self, packet: RemotePacket) -> bool {
        if self.closed || self.close_requested {
            return false;
        }
        if self.control.len() >= OUTBOUND_CONTROL_CAP {
            let evicted = match &packet {
                RemotePacket::Configure { .. } => self
                    .control
                    .iter()
                    .position(|p| matches!(p, RemotePacket::Configure { .. })),
                RemotePacket::Visibility { .. } => self
                    .control
                    .iter()
                    .position(|p| matches!(p, RemotePacket::Visibility { .. })),
                RemotePacket::Focus { .. } => self
                    .control
                    .iter()
                    .position(|p| matches!(p, RemotePacket::Focus { .. })),
                RemotePacket::SetPace { .. } => self
                    .control
                    .iter()
                    .position(|p| matches!(p, RemotePacket::SetPace { .. })),
                RemotePacket::RequestFull { .. } => self
                    .control
                    .iter()
                    .position(|p| matches!(p, RemotePacket::RequestFull { .. })),
                RemotePacket::SetClipboard { .. } => self
                    .control
                    .iter()
                    .position(|p| matches!(p, RemotePacket::SetClipboard { .. })),
                RemotePacket::DismissOverlays => self
                    .control
                    .iter()
                    .position(|p| matches!(p, RemotePacket::DismissOverlays)),
                _ => None,
            }
            .or_else(|| {
                self.control.iter().position(|p| {
                    matches!(p, RemotePacket::Pong { .. } | RemotePacket::Ping { .. })
                })
            });
            if let Some(pos) = evicted {
                self.control.remove(pos);
            } else {
                self.control.pop_front();
            }
        }
        self.control.push_back(packet);
        true
    }

    pub(super) fn close(&mut self) {
        self.closed = true;
    }

    pub(super) fn has_pending(&self) -> bool {
        self.pending_batch_ack.is_some()
            || !self.control.is_empty()
            || !self.input.is_empty()
            || self.close_requested
    }

    pub(super) fn try_pop(&mut self) -> Option<RemotePacket> {
        if let Some((last_batch_seq, window)) = self.pending_batch_ack.take() {
            return Some(RemotePacket::BatchAck {
                last_batch_seq,
                window,
            });
        }
        if let Some(ctrl) = self.control.pop_front() {
            return Some(ctrl);
        }
        if let Some(ev) = self.input.pop_front() {
            return Some(RemotePacket::Input { event: ev });
        }
        if self.close_requested {
            self.close_requested = false;
            self.closed = true;
            return Some(RemotePacket::Close);
        }
        None
    }
}

#[derive(Default)]
pub(super) struct OutboundChannel {
    state: Mutex<OutboundState>,
    ready: Condvar,
}

impl OutboundChannel {
    pub(super) fn push(&self, packet: RemotePacket) -> bool {
        let mut q = self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let accepted = q.push(packet);
        if accepted {
            self.ready.notify_one();
        }
        accepted
    }

    pub(super) fn close(&self) {
        let mut q = self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        q.close();
        self.ready.notify_all();
    }

    pub(super) fn pop(&self) -> Option<RemotePacket> {
        let mut q = self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        loop {
            if let Some(pkt) = q.try_pop() {
                return Some(pkt);
            }
            if q.closed {
                return None;
            }
            q = self
                .ready
                .wait(q)
                .unwrap_or_else(std::sync::PoisonError::into_inner);
        }
    }

    #[cfg(test)]
    pub(super) fn control_len(&self) -> usize {
        self.state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .control
            .len()
    }

    #[cfg(test)]
    pub(super) fn try_pop(&self) -> Option<RemotePacket> {
        self.state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .try_pop()
    }
}

/// Transport half-close/full-close action requested by [`OutboundTxFramer`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum TxShutdown {
    Write,
    Both,
}

/// Shared outbound close/shutdown side effects emitted by [`OutboundTxFramer`] for both
/// `writer_loop` and [`super::RemoteStreamEndpoint`].
#[derive(Debug, PartialEq, Eq)]
pub(super) struct OutboundTxEffects {
    pub(super) mark_closed: bool,
    pub(super) close_outbound: bool,
    pub(super) shutdown: Option<TxShutdown>,
    pub(super) emit_closed: Option<String>,
}

/// Outcome of staging the next outbound packet in [`OutboundTxFramer`].
#[derive(Debug, PartialEq, Eq)]
pub(super) enum OutboundTxStep {
    /// Framed bytes are staged and ready in [`OutboundTxFramer::buffered`].
    WriteReady,
    /// Outbound queue currently has no pending packets.
    Idle,
    /// Outbound transmission must stop after applying these state transitions.
    Stop(OutboundTxEffects),
}

/// Shared sans-IO outbound framing and close state machine used by both production `writer_loop`
/// and [`super::RemoteStreamEndpoint`].
///
/// Guarantees that packet framing, `DroppedPacket` handling (including dropped `Close`), `Close`
/// write half-close signaling, and transport I/O error close-and-emit-once decisions execute one
/// identical code path across threaded and sans-IO drivers.
#[derive(Default)]
pub(super) struct OutboundTxFramer {
    buf: Vec<u8>,
    offset: usize,
    is_close: bool,
    shutdown_write_pending: bool,
}

impl OutboundTxFramer {
    pub(super) fn has_buffered(&self) -> bool {
        self.offset < self.buf.len()
    }

    pub(super) fn buffered(&self) -> Option<&[u8]> {
        (self.offset < self.buf.len()).then(|| &self.buf[self.offset..])
    }

    pub(super) fn reset_frame(&mut self) {
        self.buf.clear();
        if self.buf.capacity() > 256 * 1024 {
            self.buf.shrink_to(64 * 1024);
        }
        self.offset = 0;
        self.is_close = false;
    }

    pub(super) fn prepare_tx<P, L>(&mut self, pop_next: P, on_dropped: L) -> OutboundTxStep
    where
        P: FnMut() -> Option<RemotePacket>,
        L: FnMut(&str),
    {
        self.prepare_tx_with(pop_next, write_packet_inner, on_dropped)
    }

    pub(super) fn prepare_tx_with<P, E, L>(
        &mut self,
        mut pop_next: P,
        mut encode: E,
        mut on_dropped: L,
    ) -> OutboundTxStep
    where
        P: FnMut() -> Option<RemotePacket>,
        E: FnMut(&mut Vec<u8>, &RemotePacket) -> Result<(), WritePacketError>,
        L: FnMut(&str),
    {
        if self.has_buffered() {
            return OutboundTxStep::WriteReady;
        }
        self.reset_frame();
        while let Some(packet) = pop_next() {
            let is_close = matches!(packet, RemotePacket::Close);
            match encode(&mut self.buf, &packet) {
                Ok(()) => {
                    self.is_close = is_close;
                    return OutboundTxStep::WriteReady;
                }
                Err(WritePacketError::DroppedPacket(msg)) => {
                    self.reset_frame();
                    on_dropped(&msg);
                    if is_close {
                        self.shutdown_write_pending = true;
                        return OutboundTxStep::Stop(OutboundTxEffects {
                            mark_closed: true,
                            close_outbound: true,
                            shutdown: Some(TxShutdown::Write),
                            emit_closed: None,
                        });
                    }
                }
                Err(WritePacketError::Io(err)) => {
                    self.is_close = is_close;
                    return OutboundTxStep::Stop(self.on_io_error(err));
                }
            }
        }
        OutboundTxStep::Idle
    }

    pub(super) fn advance(&mut self, written: usize) -> Option<OutboundTxEffects> {
        self.offset = self.offset.saturating_add(written).min(self.buf.len());
        if self.offset >= self.buf.len() {
            let finished_close = self.is_close;
            self.reset_frame();
            if finished_close {
                self.shutdown_write_pending = true;
                return Some(OutboundTxEffects {
                    mark_closed: false,
                    close_outbound: false,
                    shutdown: Some(TxShutdown::Write),
                    emit_closed: None,
                });
            }
        }
        None
    }

    pub(super) fn on_io_error(&mut self, err: String) -> OutboundTxEffects {
        let was_close = self.is_close;
        self.reset_frame();
        OutboundTxEffects {
            mark_closed: true,
            close_outbound: true,
            shutdown: Some(TxShutdown::Both),
            emit_closed: (!was_close).then_some(err),
        }
    }

    pub(super) fn take_shutdown_write(&mut self) -> bool {
        std::mem::take(&mut self.shutdown_write_pending)
    }
}
