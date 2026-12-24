//! Sans-IO [`RemoteStreamEndpoint`] and shared `OutboundTxFramer` state-machine tests.

use std::collections::VecDeque;
use std::io::Read;
use std::os::unix::net::UnixStream;
use std::sync::atomic::Ordering;
use std::sync::Arc;
use std::time::Duration;

use crate::frame_ring::MAX_RING_DIM;
use crate::surface::SurfaceMeta;

use super::client::{apply_writer_effects, SharedStreamState};
use super::queue::{OutboundTxEffects, OutboundTxFramer, OutboundTxStep, TxShutdown};
use super::transport::RemoteTransport;
use super::wire::WritePacketError;
use super::*;

/// Promise: sans-IO [`RemoteStreamEndpoint`] handles 1-byte-at-a-time wire framing,
/// `Ping -> Pong` replies, `Close` flush ordering, and clean EOF identically to the threaded
/// client.
#[test]
fn remote_stream_endpoint_roundtrips_byte_by_byte_framing_ping_pong_and_close() {
    let mut ep = RemoteStreamEndpoint::new();
    ep.on_connected();

    let mut incoming = Vec::new();
    write_packet(
        &mut incoming,
        &RemotePacket::Hello {
            version: REMOTE_PROTOCOL_VERSION,
            meta: SurfaceMeta {
                title: "sans-io".to_owned(),
                ..SurfaceMeta::default()
            },
            inflight_window: DEFAULT_INFLIGHT_WINDOW_DESKTOP,
            max_dim: MAX_RING_DIM,
        },
    )
    .expect("encode Hello");
    write_packet(&mut incoming, &RemotePacket::Ping { nonce: 77 }).expect("encode Ping");
    for byte in incoming {
        ep.on_rx_bytes(&[byte]);
    }

    let events = ep.drain_events();
    assert!(matches!(events.first(), Some(RemoteStreamEvent::Connected)));
    assert!(events
        .iter()
        .any(|ev| matches!(ev, RemoteStreamEvent::Hello { meta, .. } if meta.title == "sans-io")));

    assert!(ep.send(RemotePacket::Close));
    let mut wire_out = Vec::new();
    let mut saw_close_done = false;
    while let Some(chunk) = ep.next_tx_bytes() {
        let b = chunk[0];
        wire_out.push(b);
        if ep.advance_tx(1) {
            saw_close_done = true;
        }
    }
    assert!(
        saw_close_done,
        "advancing past Close must signal shutdown_write"
    );

    let mut decoded = Vec::new();
    while let Some(pkt) = try_read_packet_from_buf(&mut wire_out).expect("decode outbound") {
        decoded.push(pkt);
    }
    assert_eq!(
        decoded,
        vec![RemotePacket::Pong { nonce: 77 }, RemotePacket::Close]
    );

    ep.on_rx_eof();
    assert!(ep.is_closed());
    assert_eq!(
        ep.drain_events(),
        vec![RemoteStreamEvent::Closed { reason: None }]
    );
}

/// Promise: `on_tx_io_error` suppresses `RemoteStreamEvent::Closed` during a `Close` drain
/// and emits `Closed { reason: Some(_) }` once on a non-`Close` transmit I/O error.
#[test]
fn remote_stream_endpoint_tx_io_error_suppresses_closed_only_during_close_drain() {
    // Branch A: fatal tx I/O error while draining `RemotePacket::Close` -> marks closed and
    // closes outbound, but emits NO `Closed` error event.
    let mut ep_close = RemoteStreamEndpoint::new();
    ep_close.on_connected();
    let _ = ep_close.drain_events();
    assert!(ep_close.send(RemotePacket::Close));
    let close_bytes = ep_close.next_tx_bytes().expect("Close bytes");
    assert!(!close_bytes.is_empty());
    assert!(!ep_close.advance_tx(1));
    ep_close.on_tx_io_error("broken pipe during close".to_owned());
    assert!(ep_close.is_closed());
    assert!(!ep_close.send(RemotePacket::Visibility { visible: true }));
    assert!(
        ep_close.drain_events().is_empty(),
        "tx I/O error while draining Close must not emit RemoteStreamEvent::Closed"
    );

    // Branch B: fatal tx I/O error while draining a non-`Close` packet -> emits `Closed`
    // once with the error reason, marks closed, and closes outbound.
    let mut ep_data = RemoteStreamEndpoint::new();
    ep_data.on_connected();
    let _ = ep_data.drain_events();
    assert!(ep_data.send(RemotePacket::Visibility { visible: false }));
    let _ = ep_data.next_tx_bytes().expect("Visibility bytes");
    ep_data.on_tx_io_error("connection reset".to_owned());
    assert!(ep_data.is_closed());
    assert!(!ep_data.send(RemotePacket::Visibility { visible: true }));
    assert_eq!(
        ep_data.drain_events(),
        vec![RemoteStreamEvent::Closed {
            reason: Some("connection reset".to_owned()),
        }]
    );
    ep_data.on_tx_io_error("second reset".to_owned());
    assert!(ep_data.drain_events().is_empty());
}

/// Promise: every read-side close path (`on_rx_eof`, `on_rx_error`, peer `Close`) closes the
/// outbound queue so subsequent `send()` calls return `false`.
#[test]
fn remote_stream_endpoint_rx_close_rejects_subsequent_outbound_sends() {
    // 1. Clean peer EOF
    let mut ep_eof = RemoteStreamEndpoint::new();
    ep_eof.on_connected();
    ep_eof.on_rx_eof();
    assert!(ep_eof.is_closed());
    assert!(!ep_eof.send(RemotePacket::Visibility { visible: true }));
    assert!(!ep_eof.send(RemotePacket::Close));

    // 2. Fatal read-side transport error
    let mut ep_err = RemoteStreamEndpoint::new();
    ep_err.on_connected();
    ep_err.on_rx_error("peer reset".to_owned());
    assert!(ep_err.is_closed());
    assert!(!ep_err.send(RemotePacket::Visibility { visible: true }));
    assert!(!ep_err.send(RemotePacket::Close));

    // 3. Protocol `RemotePacket::Close` from peer
    let mut ep_peer_close = RemoteStreamEndpoint::new();
    ep_peer_close.on_connected();
    let mut wire = Vec::new();
    write_packet(&mut wire, &RemotePacket::Close).expect("encode Close");
    ep_peer_close.on_rx_bytes(&wire);
    assert!(ep_peer_close.is_closed());
    assert!(!ep_peer_close.send(RemotePacket::Visibility { visible: true }));
    assert!(!ep_peer_close.send(RemotePacket::Close));
}

/// Promise: `RemoteStreamEndpoint` emits `RemoteStreamEvent::Closed` at most once even when
/// both rx EOF/error and tx I/O error trigger in either order.
#[test]
fn remote_stream_endpoint_emits_closed_at_most_once_across_rx_and_tx_errors() {
    // Order 1: rx EOF -> tx I/O error -> rx error
    let mut ep1 = RemoteStreamEndpoint::new();
    ep1.on_connected();
    let _ = ep1.drain_events();
    assert!(ep1.send(RemotePacket::Visibility { visible: false }));
    let _ = ep1.next_tx_bytes().expect("staged Visibility");
    ep1.on_rx_eof();
    ep1.on_tx_io_error("tx broken pipe".to_owned());
    ep1.on_rx_error("late rx error".to_owned());
    assert_eq!(
        ep1.drain_events(),
        vec![RemoteStreamEvent::Closed { reason: None }],
        "must emit exactly one Closed across rx EOF + tx error + rx error"
    );

    // Order 2: tx I/O error -> rx EOF -> rx error
    let mut ep2 = RemoteStreamEndpoint::new();
    ep2.on_connected();
    let _ = ep2.drain_events();
    assert!(ep2.send(RemotePacket::Visibility { visible: false }));
    let _ = ep2.next_tx_bytes().expect("staged Visibility");
    ep2.on_tx_io_error("tx broken pipe".to_owned());
    ep2.on_rx_eof();
    ep2.on_rx_error("rx reset".to_owned());
    assert_eq!(
        ep2.drain_events(),
        vec![RemoteStreamEvent::Closed {
            reason: Some("tx broken pipe".to_owned()),
        }],
        "must emit exactly one Closed across tx error + rx EOF + rx error"
    );
}

/// Promise: a dropped `RemotePacket::Close` in the shared `OutboundTxFramer` marks `closed`,
/// closes `outbound`, and requests `Shutdown::Write` identically across both
/// `RemoteStreamEndpoint` and `writer_loop`'s `apply_writer_effects`.
#[test]
fn outbound_tx_framer_dropped_close_marks_closed_closes_outbound_and_requests_shutdown_write() {
    let mut framer = OutboundTxFramer::default();
    let mut packets = VecDeque::from([RemotePacket::Close]);
    let mut dropped_msg = String::new();
    let step = framer.prepare_tx_with(
        || packets.pop_front(),
        |_, _| {
            Err(WritePacketError::DroppedPacket(
                "injected close drop".to_owned(),
            ))
        },
        |msg| dropped_msg = msg.to_owned(),
    );
    assert_eq!(dropped_msg, "injected close drop");
    assert!(framer.take_shutdown_write());
    assert!(!framer.take_shutdown_write());
    assert_eq!(
        step,
        OutboundTxStep::Stop(OutboundTxEffects {
            mark_closed: true,
            close_outbound: true,
            shutdown: Some(TxShutdown::Write),
            emit_closed: None,
        })
    );

    // Verify `RemoteStreamEndpoint::apply_tx_effects` matches the contract.
    let mut ep = RemoteStreamEndpoint::new();
    assert!(ep.apply_tx_effects(OutboundTxEffects {
        mark_closed: true,
        close_outbound: true,
        shutdown: Some(TxShutdown::Write),
        emit_closed: None,
    }));
    assert!(ep.is_closed());
    assert!(!ep.send(RemotePacket::Visibility { visible: true }));
    assert!(ep.drain_events().is_empty());

    // Verify `apply_writer_effects` matches the exact same contract on a real Unix socketpair.
    let (client_sock, mut server_sock) = UnixStream::pair().expect("pair");
    server_sock
        .set_read_timeout(Some(Duration::from_secs(2)))
        .expect("timeout");
    let mut transport = RemoteTransport::Unix(client_sock);
    let shared = SharedStreamState::new(Arc::new(|| {}));
    apply_writer_effects(
        &mut transport,
        &shared,
        OutboundTxEffects {
            mark_closed: true,
            close_outbound: true,
            shutdown: Some(TxShutdown::Write),
            emit_closed: None,
        },
    );
    assert!(shared.closed.load(Ordering::Acquire));
    assert!(!shared
        .outbound
        .push(RemotePacket::Visibility { visible: true }));
    assert!(shared.events.0.lock().expect("events").drain().is_empty());
    // Peer observes clean EOF from `Shutdown::Write`.
    let mut buf = [0u8; 8];
    assert_eq!(server_sock.read(&mut buf).expect("peer read"), 0);
}
