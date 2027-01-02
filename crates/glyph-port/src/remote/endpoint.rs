//! Shared inbound packet decoding/dispatch and the sans-IO [`RemoteStreamEndpoint`] protocol
//! driver.

use crate::frame_ring::MAX_RING_DIM;
use crate::pane::{truncate_utf8_bytes, OverlayPlacement, PaneCursor, MAX_INLINE_CLIPBOARD_BYTES};
use crate::surface::{PixelBatch, SurfaceMeta};

use super::codec::decode_tile_batch;
use super::protocol::{RemotePacket, RemoteStreamEvent, REMOTE_PROTOCOL_VERSION};
use super::queue::{
    OutboundState, OutboundTxEffects, OutboundTxFramer, OutboundTxStep, PushBatchOutcome,
    RemoteEventQueue, TxShutdown,
};
use super::wire::try_read_packet_from_buf;

pub(super) enum DecodedInbound {
    Hello {
        version: u32,
        meta: SurfaceMeta,
        inflight_window: u16,
        max_dim: u32,
    },
    Batch(PixelBatch),
    CursorChanged(PaneCursor),
    ClipboardSet {
        text: String,
        primary: bool,
    },
    OverlayUpserted(OverlayPlacement),
    OverlayRemoved {
        id: u32,
    },
    Ping {
        nonce: u64,
    },
    Pong {
        nonce: u64,
    },
    Close,
    Ignore,
}

pub(super) fn decode_inbound_packet(
    packet: RemotePacket,
    max_dim: &mut u32,
) -> Result<DecodedInbound, String> {
    match packet {
        RemotePacket::Hello {
            version,
            meta,
            inflight_window,
            max_dim: peer_max_dim,
        } => {
            if version != REMOTE_PROTOCOL_VERSION {
                return Err(format!(
                    "unsupported remote protocol version {version} (expected {REMOTE_PROTOCOL_VERSION})"
                ));
            }
            if peer_max_dim > 0 {
                *max_dim = peer_max_dim.min(MAX_RING_DIM);
            }
            Ok(DecodedInbound::Hello {
                version,
                meta,
                inflight_window,
                max_dim: *max_dim,
            })
        }
        RemotePacket::TileBatch(batch) => {
            decode_tile_batch(batch, *max_dim).map(DecodedInbound::Batch)
        }
        RemotePacket::SetCursor { cursor } => {
            if cursor.validate_wire().is_err() {
                Ok(DecodedInbound::Ignore)
            } else {
                Ok(DecodedInbound::CursorChanged(cursor))
            }
        }
        RemotePacket::SetClipboard { text, primary } => {
            let clamped = truncate_utf8_bytes(&text, MAX_INLINE_CLIPBOARD_BYTES);
            if clamped.is_empty() {
                Ok(DecodedInbound::Ignore)
            } else {
                Ok(DecodedInbound::ClipboardSet {
                    text: clamped.to_owned(),
                    primary,
                })
            }
        }
        RemotePacket::UpsertOverlay { overlay } => {
            if overlay.validate(*max_dim).is_err() {
                Ok(DecodedInbound::Ignore)
            } else {
                Ok(DecodedInbound::OverlayUpserted(overlay))
            }
        }
        RemotePacket::RemoveOverlay { id } => {
            if id == 0 {
                Ok(DecodedInbound::Ignore)
            } else {
                Ok(DecodedInbound::OverlayRemoved { id })
            }
        }
        RemotePacket::Ping { nonce } => Ok(DecodedInbound::Ping { nonce }),
        RemotePacket::Pong { nonce } => Ok(DecodedInbound::Pong { nonce }),
        RemotePacket::Close => Ok(DecodedInbound::Close),
        RemotePacket::Configure { .. }
        | RemotePacket::BatchAck { .. }
        | RemotePacket::Visibility { .. }
        | RemotePacket::Focus { .. }
        | RemotePacket::SetPace { .. }
        | RemotePacket::RequestFull { .. }
        | RemotePacket::Input { .. }
        | RemotePacket::DismissOverlays => Ok(DecodedInbound::Ignore),
    }
}

pub(super) struct InboundAction {
    pub(super) wake: bool,
    pub(super) reply: Option<RemotePacket>,
    pub(super) close: bool,
}

pub(super) fn apply_decoded_inbound(
    decoded: DecodedInbound,
    events: &mut RemoteEventQueue,
) -> InboundAction {
    match decoded {
        DecodedInbound::Hello {
            version,
            meta,
            inflight_window,
            max_dim,
        } => {
            events.push_event(RemoteStreamEvent::Hello {
                version,
                meta,
                inflight_window,
                max_dim,
            });
            InboundAction {
                wake: true,
                reply: None,
                close: false,
            }
        }
        DecodedInbound::Batch(batch) => match events.push_batch(batch) {
            PushBatchOutcome::Queued => InboundAction {
                wake: true,
                reply: None,
                close: false,
            },
            PushBatchOutcome::DroppedAwaitingFull => InboundAction {
                wake: false,
                reply: None,
                close: false,
            },
            PushBatchOutcome::OverflowRequestFull => InboundAction {
                wake: false,
                reply: Some(RemotePacket::RequestFull {
                    reason: "mailbox_overflow".to_owned(),
                }),
                close: false,
            },
            PushBatchOutcome::DroppedOverlayCap(last_batch_seq) => InboundAction {
                wake: false,
                reply: Some(RemotePacket::BatchAck {
                    last_batch_seq,
                    window: None,
                }),
                close: false,
            },
        },
        DecodedInbound::CursorChanged(cursor) => {
            events.push_event(RemoteStreamEvent::CursorChanged(cursor));
            InboundAction {
                wake: true,
                reply: None,
                close: false,
            }
        }
        DecodedInbound::ClipboardSet { text, primary } => {
            events.push_event(RemoteStreamEvent::ClipboardSet { text, primary });
            InboundAction {
                wake: true,
                reply: None,
                close: false,
            }
        }
        DecodedInbound::OverlayUpserted(overlay) => {
            events.push_event(RemoteStreamEvent::OverlayUpserted(overlay));
            InboundAction {
                wake: true,
                reply: None,
                close: false,
            }
        }
        DecodedInbound::OverlayRemoved { id } => {
            let purged_seq = events.push_event(RemoteStreamEvent::OverlayRemoved { id });
            InboundAction {
                wake: true,
                reply: purged_seq.map(|last_batch_seq| RemotePacket::BatchAck {
                    last_batch_seq,
                    window: None,
                }),
                close: false,
            }
        }
        DecodedInbound::Ping { nonce } => InboundAction {
            wake: false,
            reply: Some(RemotePacket::Pong { nonce }),
            close: false,
        },
        DecodedInbound::Pong { nonce } => {
            events.push_event(RemoteStreamEvent::Pong { nonce });
            InboundAction {
                wake: true,
                reply: None,
                close: false,
            }
        }
        DecodedInbound::Close => InboundAction {
            wake: false,
            reply: None,
            close: true,
        },
        DecodedInbound::Ignore => InboundAction {
            wake: false,
            reply: None,
            close: false,
        },
    }
}

/// Sans-IO protocol driver sharing [`super::RemoteStreamClient`]'s production protocol components
/// without spawning OS threads or owning OS sockets.
///
/// Directly shares `OutboundState`, `OutboundTxFramer`, `RemoteEventQueue`, the wire codec
/// (`write_packet_inner` / `read_packet` / `decode_tile_batch`), `decode_inbound_packet`, and
/// `apply_decoded_inbound` with [`super::RemoteStreamClient`].
///
/// Used by deterministic `SimNet` verification suites to drive real `RemoteStreamProvider` and
/// real `glyph-port` wire framing through partial I/O, `WouldBlock`, partitions, half-close, and
/// abrupt resets.
pub struct RemoteStreamEndpoint {
    outbound: OutboundState,
    tx: OutboundTxFramer,
    events: RemoteEventQueue,
    rx_buf: Vec<u8>,
    max_dim: u32,
    closed: bool,
    closed_emitted: bool,
}

impl Default for RemoteStreamEndpoint {
    fn default() -> Self {
        Self::new()
    }
}

impl RemoteStreamEndpoint {
    #[must_use]
    pub fn new() -> Self {
        Self {
            outbound: OutboundState::default(),
            tx: OutboundTxFramer::default(),
            events: RemoteEventQueue::default(),
            rx_buf: Vec::new(),
            max_dim: MAX_RING_DIM,
            closed: false,
            closed_emitted: false,
        }
    }

    /// Record transport connect completion, queueing [`RemoteStreamEvent::Connected`].
    pub fn on_connected(&mut self) {
        if !self.closed {
            self.events.push_event(RemoteStreamEvent::Connected);
        }
    }

    /// Queue any [`RemotePacket`] through the production outbound priority queue.
    pub fn send(&mut self, packet: RemotePacket) -> bool {
        self.outbound.push(packet)
    }

    /// Drain all decoded [`RemoteStreamEvent`]s received since the last drain.
    pub fn drain_events(&mut self) -> Vec<RemoteStreamEvent> {
        self.events.drain()
    }

    #[must_use]
    pub const fn is_closed(&self) -> bool {
        self.closed
    }

    #[must_use]
    pub fn has_pending_tx(&self) -> bool {
        !self.closed && (self.tx.has_buffered() || self.outbound.has_pending())
    }

    pub(super) fn apply_tx_effects(&mut self, effects: OutboundTxEffects) -> bool {
        if effects.mark_closed {
            self.closed = true;
        }
        if effects.close_outbound {
            self.outbound.close();
        }
        if let Some(reason) = effects.emit_closed {
            self.emit_closed_once(Some(reason));
        }
        matches!(effects.shutdown, Some(TxShutdown::Write))
    }

    /// Return the next unsent framed byte slice from the outbound queue via the shared
    /// `OutboundTxFramer` state machine.
    pub fn next_tx_bytes(&mut self) -> Option<&[u8]> {
        if self.closed {
            return None;
        }
        match self.tx.prepare_tx(|| self.outbound.try_pop(), |_| {}) {
            OutboundTxStep::WriteReady => self.tx.buffered(),
            OutboundTxStep::Idle => None,
            OutboundTxStep::Stop(effects) => {
                let _ = self.apply_tx_effects(effects);
                None
            }
        }
    }

    /// Consume any pending half-close (`Shutdown::Write`) request raised when a `Close` frame
    /// finishes transmitting or is dropped during framing.
    pub fn take_shutdown_write(&mut self) -> bool {
        self.tx.take_shutdown_write()
    }

    /// Advance outbound byte progress after a partial or full nonblocking write.
    ///
    /// Returns `true` when a [`RemotePacket::Close`] frame just finished transmitting so the
    /// transport driver can half-close its write side (`shutdown_write`).
    pub fn advance_tx(&mut self, written: usize) -> bool {
        if let Some(effects) = self.tx.advance(written) {
            let _ = self.tx.take_shutdown_write();
            return self.apply_tx_effects(effects);
        }
        false
    }

    /// Handle a fatal outbound transport I/O error (`ConnectionReset`, `BrokenPipe`, etc.).
    pub fn on_tx_io_error(&mut self, err: String) {
        let effects = self.tx.on_io_error(err);
        let _ = self.apply_tx_effects(effects);
    }

    /// Feed newly read raw wire bytes from the transport and advance protocol state.
    pub fn on_rx_bytes(&mut self, bytes: &[u8]) {
        if self.closed || bytes.is_empty() {
            return;
        }
        self.rx_buf.extend_from_slice(bytes);
        loop {
            match try_read_packet_from_buf(&mut self.rx_buf) {
                Ok(Some(packet)) => match decode_inbound_packet(packet, &mut self.max_dim) {
                    Ok(decoded) => {
                        let action = apply_decoded_inbound(decoded, &mut self.events);
                        if let Some(reply) = action.reply {
                            let _ = self.outbound.push(reply);
                        }
                        if action.close {
                            self.close_from_rx(None);
                            break;
                        }
                    }
                    Err(err) => {
                        self.close_from_rx(Some(err));
                        break;
                    }
                },
                Ok(None) => break,
                Err(err) => {
                    self.close_from_rx(Some(err));
                    break;
                }
            }
        }
    }

    /// Handle clean peer EOF on the read side (`recv` returned 0 bytes).
    pub fn on_rx_eof(&mut self) {
        let reason =
            (!self.rx_buf.is_empty()).then(|| "unexpected EOF mid-remote-packet".to_owned());
        self.close_from_rx(reason);
    }

    /// Handle a fatal read-side transport error (`ConnectionReset`, etc.).
    pub fn on_rx_error(&mut self, err: String) {
        self.close_from_rx(Some(err));
    }

    fn close_from_rx(&mut self, reason: Option<String>) {
        self.closed = true;
        self.tx.reset_frame();
        self.outbound.close();
        self.emit_closed_once(reason);
    }

    fn emit_closed_once(&mut self, reason: Option<String>) {
        if !self.closed_emitted {
            self.closed_emitted = true;
            self.events.push_event(RemoteStreamEvent::Closed { reason });
        }
    }
}
