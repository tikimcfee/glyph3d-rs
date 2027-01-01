//! Inbound receiver event mailbox ([`RemoteEventQueue`]), prioritized outbound control/input
//! queue ([`OutboundState`] / [`OutboundChannel`]), and shared sans-IO outbound framing state
//! machine ([`OutboundTxFramer`]).

use std::collections::VecDeque;
use std::sync::{Condvar, Mutex};

use crate::surface::{PixelBatch, SurfaceInput};

use super::protocol::{
    RemotePacket, RemoteStreamEvent, MAX_QUEUED_CONTROL_EVENTS, MAX_QUEUED_TILE_BATCHES,
    MAX_QUEUED_TILE_BYTES_DESKTOP, OUTBOUND_CONTROL_CAP, OUTBOUND_INPUT_CAP,
};
use super::wire::{write_packet_inner, WritePacketError};

enum QueuedRemote {
    Event(RemoteStreamEvent),
    BatchSlot,
}

pub(super) enum PushBatchOutcome {
    Queued,
    DroppedAwaitingFull,
    OverflowRequestFull,
}

pub(super) struct RemoteEventQueue {
    items: VecDeque<QueuedRemote>,
    pending_batches: VecDeque<PixelBatch>,
    /// Decoded pixel bytes belonging strictly to queued delta (non-`FULL_FRAME`) patches.
    /// Kept separate from the single `FULL_FRAME` baseline so large Retina full frames (up to
    /// `MAX_DECODED_FRAME_BYTES`) never trip the delta cap on the very next small patch.
    queued_delta_bytes: usize,
    max_queued_batches: usize,
    max_queued_bytes: usize,
    awaiting_full: bool,
    /// Highest `ack_configure` observed on batches discarded during overflow or `awaiting_full`,
    /// preserved and re-attached to the next `FULL_FRAME` so configure acks are never lost.
    dropped_max_ack: Option<u64>,
}

impl Default for RemoteEventQueue {
    fn default() -> Self {
        Self {
            items: VecDeque::new(),
            pending_batches: VecDeque::new(),
            queued_delta_bytes: 0,
            max_queued_batches: MAX_QUEUED_TILE_BATCHES,
            max_queued_bytes: MAX_QUEUED_TILE_BYTES_DESKTOP,
            awaiting_full: false,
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
    pub(super) fn push_event(&mut self, ev: RemoteStreamEvent) {
        if self.items.len() >= MAX_QUEUED_CONTROL_EVENTS {
            if let Some(pos) = self.items.iter().position(|i| {
                matches!(
                    i,
                    QueuedRemote::Event(
                        RemoteStreamEvent::Pong { .. } | RemoteStreamEvent::Hello { .. }
                    )
                )
            }) {
                self.items.remove(pos);
            }
        }
        self.items.push_back(QueuedRemote::Event(ev));
    }

    /// Push a decoded [`PixelBatch`]:
    /// - A `FULL_FRAME` batch supersedes all older un-uploaded batches while preserving
    ///   `max(ack_configure)` (including acks from previously dropped overflow/awaiting-full
    ///   batches) and resetting `queued_delta_bytes` to `0`.
    /// - A patch batch never drops individual older delta rects: if the mailbox exceeds
    ///   `max_queued_batches` or cumulative follow-up delta bytes exceed `max_queued_bytes`, it
    ///   clears all queued batches (preserving their `max(ack_configure)`), enters
    ///   `awaiting_full = true`, and asks the caller to send `RequestFull`.
    pub(super) fn push_batch(&mut self, mut batch: PixelBatch) -> PushBatchOutcome {
        let bytes = batch_byte_len(&batch);
        if batch.full_frame {
            let mut max_ack = batch.ack_configure;
            fold_max_ack(&mut max_ack, self.dropped_max_ack.take());
            for old in self.pending_batches.drain(..) {
                fold_max_ack(&mut max_ack, old.ack_configure);
            }
            batch.ack_configure = max_ack;
            self.queued_delta_bytes = 0;
            self.awaiting_full = false;
            self.items
                .retain(|item| !matches!(item, QueuedRemote::BatchSlot));
            self.pending_batches.push_back(batch);
            self.items.push_back(QueuedRemote::BatchSlot);
            return PushBatchOutcome::Queued;
        }

        if self.awaiting_full {
            fold_max_ack(&mut self.dropped_max_ack, batch.ack_configure);
            return PushBatchOutcome::DroppedAwaitingFull;
        }

        if self.pending_batches.len() >= self.max_queued_batches
            || (self.queued_delta_bytes > 0
                && self.queued_delta_bytes.saturating_add(bytes) > self.max_queued_bytes)
        {
            for old in self.pending_batches.drain(..) {
                fold_max_ack(&mut self.dropped_max_ack, old.ack_configure);
            }
            fold_max_ack(&mut self.dropped_max_ack, batch.ack_configure);
            self.queued_delta_bytes = 0;
            self.awaiting_full = true;
            self.items
                .retain(|item| !matches!(item, QueuedRemote::BatchSlot));
            return PushBatchOutcome::OverflowRequestFull;
        }

        self.queued_delta_bytes = self.queued_delta_bytes.saturating_add(bytes);
        self.pending_batches.push_back(batch);
        self.items.push_back(QueuedRemote::BatchSlot);
        PushBatchOutcome::Queued
    }

    pub(super) fn pop_front(&mut self) -> Option<RemoteStreamEvent> {
        while let Some(item) = self.items.pop_front() {
            match item {
                QueuedRemote::Event(ev) => return Some(ev),
                QueuedRemote::BatchSlot => {
                    if let Some(batch) = self.pending_batches.pop_front() {
                        if !batch.full_frame {
                            self.queued_delta_bytes = self
                                .queued_delta_bytes
                                .saturating_sub(batch_byte_len(&batch));
                        }
                        return Some(RemoteStreamEvent::Batch(batch));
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
                let prev_window = self.pending_batch_ack.and_then(|(_, w)| w);
                self.pending_batch_ack = Some((last_batch_seq, window.or(prev_window)));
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
