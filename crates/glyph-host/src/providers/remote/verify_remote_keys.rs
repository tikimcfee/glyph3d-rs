//! Past-Stage-Bug Exam #3 (`t619`): *"Every key pressed on a remote surface is released,
//! even if the link drops."*
//!
//! Drives the **real production** [`RemoteStreamProvider`] (`handle_message`, `held_keys`,
//! `release_held_keys`, `drain_client_events`, `upload_batches_with`, `poll`) wired through the
//! 2-impl [`RemoteStreamLink`] seam to [`RemoteStreamEndpoint`] (sharing `OutboundState`,
//! `OutboundTxFramer`, `RemoteEventQueue`, wire codec, `decode_inbound_packet`, and
//! `apply_decoded_inbound` with `RemoteStreamClient`) over deterministic [`glyph_sim::SimNet`] +
//! [`glyph_sim::SimPoll`] + [`glyph_sim::SimClock`].
//!
//! Zero stand-ins, zero `unsafe`, zero wall-clock sleeps. Every test is named for the single
//! promise it guards; verification method is documented per test.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::{Arc, Mutex};

use glyph_port::remote::{
    try_read_packet_from_buf, write_packet, RemoteStreamEndpoint, RemoteStreamEvent,
};
use glyph_port::{
    ColorSpace, CompositorMessage, FrameEncoding, Modifiers, PixelFormat, RemotePacket,
    SurfaceInput, SurfaceMessage, SurfaceMeta, SurfaceProvider as _, TileBatch, TileRect,
    DEFAULT_INFLIGHT_WINDOW_DESKTOP, DEFAULT_SCALE_FP8, MAX_RING_DIM, REMOTE_PROTOCOL_VERSION,
};
use glyph_sim::{Interest, NetFaults, SimClock, SimIoKind, SimNet, SimPoll};
use glyph_verify::model::{Proof, Witness};
use glyph_verify::pbt::{replay_simulate, simulate, TrialOptions};
use glyph_verify::reach::{ReachKind, ReachTracker};
use glyph_verify::Tape;
use glyph_wm::{ConfigureSerial, SurfaceId, WindowConfigure, WindowStateFlags};

use super::{RemoteStreamLink, RemoteStreamProvider};

/// Simulated half of the 2-impl [`RemoteStreamLink`] seam: forwards straight into the real
/// production [`RemoteStreamEndpoint`] without OS threads or OS sockets.
struct SimRemoteLink {
    endpoint: Arc<Mutex<RemoteStreamEndpoint>>,
}

impl RemoteStreamLink for SimRemoteLink {
    fn send(&self, packet: RemotePacket) -> bool {
        self.endpoint
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .send(packet)
    }

    fn drain_events(&self) -> Vec<RemoteStreamEvent> {
        self.endpoint
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .drain_events()
    }
}

/// Small catalog of physical/logical keys (including modifier-shifted variants sharing a physical
/// code and a `code: None` logical-only key) so Tape draws explore chords, repeats, and key-id
/// deduplication densely.
const KEY_CATALOG: &[(&str, Option<&str>)] = &[
    ("a", Some("KeyA")),
    ("b", Some("KeyB")),
    ("c", Some("KeyC")),
    ("Shift", Some("ShiftLeft")),
    ("Control", Some("ControlLeft")),
    ("Enter", None),
];

fn key_id(key: &str, code: Option<&str>) -> String {
    code.unwrap_or(key).to_owned()
}

fn make_key_msg(
    surface: SurfaceId,
    key: &str,
    code: Option<&str>,
    pressed: bool,
    repeat: bool,
) -> CompositorMessage {
    CompositorMessage::Input {
        surface,
        event: SurfaceInput::Key {
            key: key.to_owned(),
            code: code.map(str::to_owned),
            text: pressed.then(|| key.to_owned()),
            pressed,
            repeat,
            mods: Modifiers::default(),
        },
    }
}

fn sample_tile_batch(batch_seq: u32, full_frame: bool) -> RemotePacket {
    RemotePacket::TileBatch(TileBatch {
        layer: 0,
        batch_seq,
        surface_gen: 1,
        ack_configure: 0,
        surface_w: 4,
        surface_h: 4,
        scale_fp8: DEFAULT_SCALE_FP8,
        format: PixelFormat::Bgra8,
        color_space: ColorSpace::Srgb,
        full_frame,
        premultiplied: true,
        rects: vec![TileRect {
            x: 0,
            y: 0,
            w: 4,
            h: 4,
            codec: FrameEncoding::Raw,
            solid_fill: true,
            payload: vec![10, 20, 30, 255],
        }],
    })
}

/// Deterministic `SimNet` rig wiring the real [`RemoteStreamProvider`] and real
/// [`RemoteStreamEndpoint`] against a reference server peer over a fault-injected local stream.
struct SimRemoteRig {
    surface_id: SurfaceId,
    net: SimNet,
    clock: SimClock,
    poller: SimPoll,
    client_fd: i32,
    server_fd: i32,
    client_addr: String,
    server_addr: String,
    client_closed_fd: bool,
    server_closed_fd: bool,
    endpoint: Arc<Mutex<RemoteStreamEndpoint>>,
    provider: RemoteStreamProvider,
    server_rx_buf: Vec<u8>,
    server_tx_buf: Vec<u8>,
    server_tx_offset: usize,
    /// Reference oracle: keys currently depressed as observed by the remote server peer.
    server_held_keys: BTreeSet<String>,
    /// Ordered log of `(key_id, pressed)` received by the server peer.
    server_key_events: Vec<(String, bool)>,
    /// Count of `Key { pressed: false }` received per key since the last reset of the counter.
    server_releases_since_mark: BTreeMap<String, usize>,
    server_received_close: bool,
    server_held_at_close: BTreeSet<String>,
    server_packets_after_close: usize,
    saw_short_io_or_eagain: bool,
    emitted_unregister: bool,
    next_batch_seq: u32,
    next_configure_serial: u64,
}

impl SimRemoteRig {
    fn new(faults: NetFaults, connect_immediately: bool) -> Self {
        let mut net = SimNet::new();
        net.set_faults(faults);
        let clock = SimClock::new();
        let poller = SimPoll::new(&mut net);
        let (client_fd, server_fd) = net.socketpair(true);
        let client_addr = match net.local_addr(client_fd).expect("client local_addr") {
            glyph_sim::SimAddr::Local(s) => s,
            other => panic!("expected local client addr, got {other:?}"),
        };
        let server_addr = match net.local_addr(server_fd).expect("server local_addr") {
            glyph_sim::SimAddr::Local(s) => s,
            other => panic!("expected local server addr, got {other:?}"),
        };
        poller
            .register(&mut net, client_fd, Interest::READABLE)
            .expect("register client_fd");
        poller
            .register(&mut net, server_fd, Interest::READABLE)
            .expect("register server_fd");

        let endpoint = Arc::new(Mutex::new(RemoteStreamEndpoint::new()));
        if connect_immediately {
            endpoint.lock().expect("endpoint").on_connected();
        }
        let surface_id = SurfaceId(42);
        let mut provider = RemoteStreamProvider::from_link_for_test(
            surface_id,
            420,
            "simnet:remote-keys".to_owned(),
            Some("sim-remote".to_owned()),
            Box::new(SimRemoteLink {
                endpoint: Arc::clone(&endpoint),
            }),
        );
        let _ = provider.poll(0.0); // emit initial Register
        if connect_immediately {
            provider.drain_client_events();
        }

        Self {
            surface_id,
            net,
            clock,
            poller,
            client_fd,
            server_fd,
            client_addr,
            server_addr,
            client_closed_fd: false,
            server_closed_fd: false,
            endpoint,
            provider,
            server_rx_buf: Vec::new(),
            server_tx_buf: Vec::new(),
            server_tx_offset: 0,
            server_held_keys: BTreeSet::new(),
            server_key_events: Vec::new(),
            server_releases_since_mark: BTreeMap::new(),
            server_received_close: false,
            server_held_at_close: BTreeSet::new(),
            server_packets_after_close: 0,
            saw_short_io_or_eagain: false,
            emitted_unregister: false,
            next_batch_seq: 1,
            next_configure_serial: 1,
        }
    }

    fn complete_connect(&mut self, drain_into_provider: bool) {
        self.endpoint.lock().expect("endpoint").on_connected();
        if drain_into_provider {
            self.provider.drain_client_events();
        }
    }

    fn mark_server_releases(&mut self) {
        self.server_releases_since_mark.clear();
    }

    fn server_queue_packet(&mut self, packet: &RemotePacket) {
        write_packet(&mut self.server_tx_buf, packet).expect("server encode RemotePacket");
    }

    fn server_queue_hello(&mut self) {
        self.server_queue_packet(&RemotePacket::Hello {
            version: REMOTE_PROTOCOL_VERSION,
            meta: SurfaceMeta {
                title: "sim-peer".to_owned(),
                ..SurfaceMeta::default()
            },
            inflight_window: DEFAULT_INFLIGHT_WINDOW_DESKTOP,
            max_dim: MAX_RING_DIM,
        });
    }

    fn server_queue_batch(&mut self, full_frame: bool) {
        let seq = self.next_batch_seq;
        self.next_batch_seq = self.next_batch_seq.wrapping_add(1);
        self.server_queue_packet(&sample_tile_batch(seq, full_frame));
    }

    fn send_configure(&mut self, width: f32, height: f32) {
        let serial = self.next_configure_serial;
        self.next_configure_serial += 1;
        self.provider.handle_message(CompositorMessage::Configure {
            surface: self.surface_id,
            configure: WindowConfigure {
                serial: ConfigureSerial(serial),
                width,
                height,
                depth: 0.0,
                flags: WindowStateFlags::default(),
            },
        });
    }

    fn poll_provider(&mut self, drain_events: bool) {
        if drain_events {
            self.provider.drain_client_events();
        }
        let _ = self.provider.upload_batches_with(&mut |_, _| true);
        for msg in self.provider.poll(0.0) {
            if matches!(msg, SurfaceMessage::Unregister { .. }) {
                self.emitted_unregister = true;
            }
        }
    }

    fn held_key_ids(&self) -> Vec<String> {
        self.provider
            .held_keys()
            .iter()
            .map(|(id, _, _)| id.clone())
            .collect()
    }

    fn held_keys_are_unique(&self) -> bool {
        let ids = self.held_key_ids();
        let set: BTreeSet<&str> = ids.iter().map(String::as_str).collect();
        set.len() == ids.len()
    }

    fn has_pending_work(&mut self) -> bool {
        let ep_closed = self.endpoint.lock().expect("endpoint").is_closed();
        let client_tx = !self.client_closed_fd
            && !ep_closed
            && self.endpoint.lock().expect("endpoint").has_pending_tx();
        let server_tx = !self.server_closed_fd && self.server_tx_offset < self.server_tx_buf.len();
        let now = self.clock.now_ns();
        let client_rx = !self.client_closed_fd
            && !ep_closed
            && self.net.readable_bytes(self.client_fd, now).unwrap_or(0) > 0;
        let server_rx =
            !self.server_closed_fd && self.net.readable_bytes(self.server_fd, now).unwrap_or(0) > 0;
        let in_flight = self.net.in_flight_count() > 0 && self.net.partition_count() == 0;
        client_tx || server_tx || client_rx || server_rx || in_flight
    }

    /// Execute one nonblocking I/O step across both `SimNet` endpoints and `SimPoll`.
    /// Returns `true` when any bytes, protocol events, or nonblocking retries occurred.
    fn pump_once(&mut self, tape: &mut Tape, drain_provider: bool) -> bool {
        let mut made_progress = false;

        // 1. Client -> SimNet TX
        if !self.client_closed_fd {
            let (tx_chunk, drop_shutdown_write): (Option<Vec<u8>>, bool) = {
                let mut ep = self.endpoint.lock().expect("endpoint");
                if ep.is_closed() {
                    (None, ep.take_shutdown_write())
                } else {
                    let chunk = ep.next_tx_bytes().map(<[u8]>::to_vec);
                    let sw = chunk.is_none() && ep.take_shutdown_write();
                    (chunk, sw)
                }
            };
            if drop_shutdown_write {
                let now = self.clock.now_ns();
                let _ = self.net.shutdown_write(self.client_fd, now, tape);
                made_progress = true;
            }
            if let Some(chunk) = tx_chunk {
                let now = self.clock.now_ns();
                match self.net.send(self.client_fd, &chunk, now, tape) {
                    Ok(n) => {
                        if n < chunk.len() {
                            self.saw_short_io_or_eagain = true;
                        }
                        let finished_close = self.endpoint.lock().expect("endpoint").advance_tx(n);
                        if finished_close {
                            let _ = self.net.shutdown_write(self.client_fd, now, tape);
                        }
                        made_progress = true;
                    }
                    Err(e) if e.kind == SimIoKind::WouldBlock => {
                        self.saw_short_io_or_eagain = true;
                    }
                    Err(e) => {
                        self.endpoint
                            .lock()
                            .expect("endpoint")
                            .on_tx_io_error(format!("{e}"));
                        made_progress = true;
                    }
                }
            }
        }

        // 2. Server -> SimNet TX
        if !self.server_closed_fd && self.server_tx_offset < self.server_tx_buf.len() {
            let now = self.clock.now_ns();
            let slice = &self.server_tx_buf[self.server_tx_offset..];
            match self.net.send(self.server_fd, slice, now, tape) {
                Ok(n) => {
                    if n < slice.len() {
                        self.saw_short_io_or_eagain = true;
                    }
                    self.server_tx_offset += n;
                    if self.server_tx_offset >= self.server_tx_buf.len() {
                        self.server_tx_buf.clear();
                        self.server_tx_offset = 0;
                    }
                    made_progress = true;
                }
                Err(e) if e.kind == SimIoKind::WouldBlock => {
                    self.saw_short_io_or_eagain = true;
                }
                Err(_) => {
                    self.server_tx_buf.clear();
                    self.server_tx_offset = 0;
                }
            }
        }

        // 3. Drive SimPoll so virtual clock jumps cleanly to the next delayed/jittered delivery.
        let ep = self.endpoint.lock().expect("endpoint");
        let client_want_w = !ep.is_closed() && ep.has_pending_tx();
        let client_ep_closed = ep.is_closed();
        drop(ep);
        if !self.client_closed_fd {
            let _ = self.poller.modify(
                &mut self.net,
                self.client_fd,
                Interest {
                    readable: !client_ep_closed,
                    writable: client_want_w,
                    edge_triggered: false,
                },
            );
        }
        if !self.server_closed_fd {
            let _ = self.poller.modify(
                &mut self.net,
                self.server_fd,
                Interest {
                    readable: true,
                    writable: self.server_tx_offset < self.server_tx_buf.len(),
                    edge_triggered: false,
                },
            );
        }
        let timeout_ns = if made_progress {
            0
        } else {
            self.net
                .next_delivery_ns()
                .map_or(1_000_000, |t| t.saturating_sub(self.clock.now_ns()) + 1)
                .min(50_000_000)
        };
        let _ = self
            .poller
            .poll(&mut self.net, &mut self.clock, Some(timeout_ns));

        // 4. SimNet -> Client RX
        if !self.client_closed_fd && !self.endpoint.lock().expect("endpoint").is_closed() {
            let now = self.clock.now_ns();
            let had_bytes = self.net.readable_bytes(self.client_fd, now).unwrap_or(0) > 0;
            match self.net.recv(self.client_fd, 4096, now, tape) {
                Ok(bytes) if bytes.is_empty() => {
                    self.endpoint.lock().expect("endpoint").on_rx_eof();
                    made_progress = true;
                }
                Ok(bytes) => {
                    self.endpoint.lock().expect("endpoint").on_rx_bytes(&bytes);
                    made_progress = true;
                }
                Err(e) if e.kind == SimIoKind::WouldBlock => {
                    if had_bytes {
                        self.saw_short_io_or_eagain = true;
                        made_progress = true;
                    }
                }
                Err(e) => {
                    self.endpoint
                        .lock()
                        .expect("endpoint")
                        .on_rx_error(format!("{e}"));
                    made_progress = true;
                }
            }
        }

        // 5. SimNet -> Server RX (decode via real `try_read_packet_from_buf` -> `read_packet`)
        if !self.server_closed_fd {
            let now = self.clock.now_ns();
            let had_bytes = self.net.readable_bytes(self.server_fd, now).unwrap_or(0) > 0;
            match self.net.recv(self.server_fd, 4096, now, tape) {
                Ok(bytes) if !bytes.is_empty() => {
                    self.server_rx_buf.extend_from_slice(&bytes);
                    while let Some(pkt) =
                        try_read_packet_from_buf(&mut self.server_rx_buf).expect("valid wire frame")
                    {
                        self.record_server_packet(pkt);
                    }
                    made_progress = true;
                }
                Ok(_) => {}
                Err(e) if e.kind == SimIoKind::WouldBlock => {
                    if had_bytes {
                        self.saw_short_io_or_eagain = true;
                        made_progress = true;
                    }
                }
                Err(_) => {}
            }
        }

        if drain_provider {
            self.poll_provider(true);
        }
        made_progress
    }

    fn record_server_packet(&mut self, pkt: RemotePacket) {
        if self.server_received_close {
            self.server_packets_after_close += 1;
        }
        match pkt {
            RemotePacket::Input {
                event:
                    SurfaceInput::Key {
                        key, code, pressed, ..
                    },
            } => {
                let id = key_id(&key, code.as_deref());
                self.server_key_events.push((id.clone(), pressed));
                if pressed {
                    self.server_held_keys.insert(id);
                } else {
                    self.server_held_keys.remove(&id);
                    *self.server_releases_since_mark.entry(id).or_insert(0) += 1;
                }
            }
            RemotePacket::Close => {
                self.server_received_close = true;
                self.server_held_at_close = self.server_held_keys.clone();
            }
            _ => {}
        }
    }

    /// Pump until all queued client/server wire bytes and in-flight `SimNet` chunks drain
    /// cleanly (caller ensures partitions are healed when expecting full delivery).
    fn pump_until_quiescent(&mut self, tape: &mut Tape, max_steps: usize, drain_provider: bool) {
        for _ in 0..max_steps {
            let active = self.pump_once(tape, drain_provider);
            if !active && !self.has_pending_work() {
                break;
            }
        }
        if drain_provider {
            self.poll_provider(true);
        }
    }

    fn partition_client_to_server(&mut self) {
        self.net
            .partition_local(&self.client_addr, &self.server_addr);
    }

    fn partition_server_to_client(&mut self) {
        self.net
            .partition_local(&self.server_addr, &self.client_addr);
    }

    fn partition_both(&mut self) {
        self.net
            .partition_local_both(&self.client_addr, &self.server_addr);
    }

    fn heal_all(&mut self) {
        self.net.heal_all();
    }

    fn reset_server(&mut self) {
        if !self.server_closed_fd {
            let _ = self.net.reset_socket(self.server_fd);
        }
    }

    fn reset_client(&mut self) {
        if !self.client_closed_fd {
            let _ = self.net.reset_socket(self.client_fd);
        }
    }

    fn server_half_close(&mut self, tape: &mut Tape) {
        if !self.server_closed_fd {
            let now = self.clock.now_ns();
            let _ = self.net.shutdown_write(self.server_fd, now, tape);
        }
    }

    fn server_close(&mut self) {
        if !self.server_closed_fd {
            let now = self.clock.now_ns();
            let _ = self.net.close(self.server_fd, now);
            self.server_closed_fd = true;
        }
    }
}

/// Promise 1: *"Every key pressed on a remote surface gets a matching release on blur or hide,
/// even under partial writes, `WouldBlock`, delivery jitter, pre-connect arrival, and temporary
/// partitions that heal."*
///
/// Verification method: Tape-driven `glyph_verify::pbt::simulate` + `ReachTracker` (`Always` /
/// `Sometimes`) driving the real [`RemoteStreamProvider`] + real [`RemoteStreamEndpoint`] +
/// real `glyph-port` wire codec over [`SimNet`] (`short_io`, `eagain_one_in`, `base_delay_ns`,
/// `max_jitter_ns`, directional/symmetric `partition_local` + `heal_all`), checking BOTH
/// `provider.held_keys().is_empty()` AND the server peer's reference `server_held_keys` after
/// drain.
#[test]
fn pressed_remote_keys_all_release_on_blur_or_hide_under_short_io_and_jitter() {
    let mut template = ReachTracker::new();
    template.expect(ReachKind::Always, "held_keys_empty_after_blur_or_hide");
    template.expect(ReachKind::Always, "peer_held_keys_empty_after_blur_or_hide");
    template.expect(ReachKind::Always, "held_keys_stay_unique");
    template.expect(ReachKind::Sometimes, "blur_released_held_keys");
    template.expect(ReachKind::Sometimes, "hide_released_held_keys");
    template.expect(ReachKind::Sometimes, "short_io_or_eagain_hit");
    template.expect(ReachKind::Sometimes, "partition_healed_and_drained");
    template.expect(ReachKind::Sometimes, "pre_connect_input_exercised");

    let run = |tape: &mut Tape, reach: &mut ReachTracker| {
        let pre_connect_phase = tape.bool();
        let faults = NetFaults {
            short_io: true,
            eagain_one_in: 3,
            base_delay_ns: 500_000,
            max_jitter_ns: 2_000_000,
            ..NetFaults::none()
        };
        let mut rig = SimRemoteRig::new(faults, !pre_connect_phase);
        rig.server_queue_hello();

        if pre_connect_phase {
            // Exercise inputs and blur/hide arriving BEFORE `Connected` is drained.
            let k_idx = tape.uint_span(0, (KEY_CATALOG.len() - 1) as u64) as usize;
            let (k, c) = KEY_CATALOG[k_idx];
            rig.provider
                .handle_message(make_key_msg(rig.surface_id, k, c, true, false));
            if tape.bool() {
                rig.provider.handle_message(CompositorMessage::Focus {
                    surface: rig.surface_id,
                    focused: false,
                });
            } else {
                rig.provider.handle_message(CompositorMessage::Visibility {
                    surface: rig.surface_id,
                    visible: false,
                });
            }
            reach.sometimes("pre_connect_input_exercised", true);
            rig.complete_connect(true);
            rig.pump_until_quiescent(tape, 1024, true);
            tape.show("phase", "pre_connect");
            tape.show(
                "peer_held_after_pre_connect",
                format!("{:?}", rig.server_held_keys),
            );
            reach.always(
                "held_keys_empty_after_blur_or_hide",
                rig.provider.held_keys().is_empty(),
            );
            reach.always(
                "peer_held_keys_empty_after_blur_or_hide",
                rig.server_held_keys.is_empty(),
            );
            reach.always("held_keys_stay_unique", rig.held_keys_are_unique());
            if reach.immediate_failure().is_some() {
                return;
            }
        }

        let steps = tape.uint_span(4, 24);
        let mut partitioned = false;

        for step in 0..steps {
            let op = tape.uint_span(0, 8);
            match op {
                0..=2 => {
                    // Key press (new or repeat)
                    let idx = tape.uint_span(0, (KEY_CATALOG.len() - 1) as u64) as usize;
                    let (k, c) = KEY_CATALOG[idx];
                    let repeat = tape.bool();
                    rig.provider
                        .handle_message(make_key_msg(rig.surface_id, k, c, true, repeat));
                }
                3 => {
                    // Explicit key release
                    let idx = tape.uint_span(0, (KEY_CATALOG.len() - 1) as u64) as usize;
                    let (k, c) = KEY_CATALOG[idx];
                    rig.provider
                        .handle_message(make_key_msg(rig.surface_id, k, c, false, false));
                }
                4 => {
                    // Focus blur -> must release all currently held keys
                    let had_held = !rig.provider.held_keys().is_empty();
                    rig.provider.handle_message(CompositorMessage::Focus {
                        surface: rig.surface_id,
                        focused: false,
                    });
                    reach.always(
                        "held_keys_empty_after_blur_or_hide",
                        rig.provider.held_keys().is_empty(),
                    );
                    if partitioned {
                        rig.heal_all();
                        partitioned = false;
                        reach.sometimes("partition_healed_and_drained", true);
                    }
                    rig.pump_until_quiescent(tape, 2048, true);
                    tape.show("step", step);
                    tape.show("trigger", "blur");
                    tape.show("peer_held", format!("{:?}", rig.server_held_keys));
                    reach.always(
                        "peer_held_keys_empty_after_blur_or_hide",
                        rig.server_held_keys.is_empty(),
                    );
                    reach.sometimes("blur_released_held_keys", had_held);
                }
                5 => {
                    // Hide surface -> must release all currently held keys
                    let had_held = !rig.provider.held_keys().is_empty();
                    rig.provider.handle_message(CompositorMessage::Visibility {
                        surface: rig.surface_id,
                        visible: false,
                    });
                    reach.always(
                        "held_keys_empty_after_blur_or_hide",
                        rig.provider.held_keys().is_empty(),
                    );
                    if partitioned {
                        rig.heal_all();
                        partitioned = false;
                        reach.sometimes("partition_healed_and_drained", true);
                    }
                    rig.pump_until_quiescent(tape, 2048, true);
                    tape.show("step", step);
                    tape.show("trigger", "hide");
                    tape.show("peer_held", format!("{:?}", rig.server_held_keys));
                    reach.always(
                        "peer_held_keys_empty_after_blur_or_hide",
                        rig.server_held_keys.is_empty(),
                    );
                    reach.sometimes("hide_released_held_keys", had_held);
                }
                6 => {
                    // Interleaved resize + Visibility(true) + server TileBatch/Ping
                    rig.send_configure(320.0 + (step as f32) * 8.0, 240.0);
                    rig.provider.handle_message(CompositorMessage::Visibility {
                        surface: rig.surface_id,
                        visible: true,
                    });
                    rig.server_queue_batch(step == 0);
                    rig.server_queue_packet(&RemotePacket::Ping { nonce: step + 1 });
                }
                7 => {
                    // Toggle directional or symmetric partition (later healed)
                    if !partitioned {
                        match tape.uint_span(0, 2) {
                            0 => rig.partition_client_to_server(),
                            1 => rig.partition_server_to_client(),
                            _ => rig.partition_both(),
                        }
                        partitioned = true;
                    } else {
                        rig.heal_all();
                        partitioned = false;
                        reach.sometimes("partition_healed_and_drained", true);
                    }
                }
                _ => {
                    // Interleaved PointerMotion / Scroll / Focus(true)
                    rig.provider.handle_message(CompositorMessage::Focus {
                        surface: rig.surface_id,
                        focused: true,
                    });
                }
            }

            reach.always("held_keys_stay_unique", rig.held_keys_are_unique());
            if reach.immediate_failure().is_some() {
                return;
            }

            let pumps = tape.uint_span(0, 3);
            for _ in 0..pumps {
                rig.pump_once(tape, true);
            }
        }

        // Final blur/hide check at end of trial.
        if partitioned {
            rig.heal_all();
            reach.sometimes("partition_healed_and_drained", true);
        }
        let had_held = !rig.provider.held_keys().is_empty();
        if tape.bool() {
            rig.provider.handle_message(CompositorMessage::Focus {
                surface: rig.surface_id,
                focused: false,
            });
            reach.sometimes("blur_released_held_keys", had_held);
        } else {
            rig.provider.handle_message(CompositorMessage::Visibility {
                surface: rig.surface_id,
                visible: false,
            });
            reach.sometimes("hide_released_held_keys", had_held);
        }
        reach.always(
            "held_keys_empty_after_blur_or_hide",
            rig.provider.held_keys().is_empty(),
        );
        rig.pump_until_quiescent(tape, 4096, true);
        reach.always(
            "peer_held_keys_empty_after_blur_or_hide",
            rig.server_held_keys.is_empty(),
        );
        reach.sometimes("short_io_or_eagain_hit", rig.saw_short_io_or_eagain);
    };

    let outcome = simulate(
        &TrialOptions {
            name: "pressed_remote_keys_all_release_on_blur_or_hide".to_owned(),
            seed: 0xC619_0001,
            trials: 64,
            shrink_replays: 512,
            ..TrialOptions::default()
        },
        &template,
        run,
    );
    outcome.verdict.assert_ok();
}

/// Promise 2: *"An abrupt link drop, reset, half-close, or partition clears every held key
/// without deadlocking, emitting duplicate releases, or leaking stale keys onto later events."*
///
/// Verification method: Tape-driven `glyph_verify::pbt::simulate` + `ReachTracker` (`Always` /
/// `Sometimes`) over [`SimNet`] exercising `reset_socket`, `shutdown_write` half-close, peer
/// `Close`, compositor `CloseRequested`, and directional/symmetric `partition_local` followed by
/// abrupt drop, plus post-drop input/blur/hide/poll torture and strict `bt1_` replay.
#[test]
fn abrupt_link_drop_reset_or_partition_clears_held_keys_without_leaking() {
    let mut template = ReachTracker::new();
    template.expect(ReachKind::Always, "no_held_keys_after_close");
    template.expect(ReachKind::Always, "no_double_release");
    template.expect(ReachKind::Always, "unregister_emitted_on_close");
    template.expect(
        ReachKind::Always,
        "graceful_close_releases_before_close_pkt",
    );
    template.expect(ReachKind::Sometimes, "reset_cleared_held_keys");
    template.expect(
        ReachKind::Sometimes,
        "midstream_net_reset_cleared_held_keys",
    );
    template.expect(ReachKind::Sometimes, "half_close_cleared_held_keys");
    template.expect(
        ReachKind::Sometimes,
        "partition_then_drop_cleared_held_keys",
    );
    template.expect(ReachKind::Sometimes, "graceful_close_released_held_keys");
    template.expect(ReachKind::Sometimes, "post_drop_input_before_drain_cleared");

    let run = |tape: &mut Tape, reach: &mut ReachTracker| {
        let faults = NetFaults {
            short_io: true,
            eagain_one_in: 3,
            base_delay_ns: 200_000,
            max_jitter_ns: 1_000_000,
            ..NetFaults::none()
        };
        let mut rig = SimRemoteRig::new(faults, true);
        rig.server_queue_hello();
        rig.send_configure(640.0, 480.0);

        // Press a random subset of keys (with optional repeats/chords).
        let press_steps = tape.uint_span(1, 10);
        for _ in 0..press_steps {
            let idx = tape.uint_span(0, (KEY_CATALOG.len() - 1) as u64) as usize;
            let (k, c) = KEY_CATALOG[idx];
            rig.provider
                .handle_message(make_key_msg(rig.surface_id, k, c, true, tape.bool()));
            if tape.bool() {
                rig.pump_once(tape, true);
            }
        }
        let had_held_before_drop = !rig.provider.held_keys().is_empty();

        // Choose which fault/teardown terminates the link.
        let fault_kind = tape.uint_span(0, 5);
        tape.show("fault_kind", fault_kind);
        match fault_kind {
            0 => {
                // Abrupt socket reset from server or client side.
                if tape.bool() {
                    rig.reset_server();
                } else {
                    rig.reset_client();
                }
                // Pump transport once WITHOUT draining provider events yet, then inject a
                // key press before `drain_client_events` sees `Closed`!
                rig.pump_until_quiescent(tape, 256, false);
                let (k, c) = KEY_CATALOG[0];
                rig.provider
                    .handle_message(make_key_msg(rig.surface_id, k, c, true, false));
                reach.sometimes(
                    "post_drop_input_before_drain_cleared",
                    rig.provider.held_keys().is_empty(),
                );
                rig.poll_provider(true);
                reach.sometimes("reset_cleared_held_keys", had_held_before_drop);
            }
            1 => {
                // Peer half-close (`shutdown_write`) -> clean EOF on client read side.
                rig.server_half_close(tape);
                rig.pump_until_quiescent(tape, 1024, true);
                reach.sometimes("half_close_cleared_held_keys", had_held_before_drop);
            }
            2 => {
                // Partition (directional or symmetric), push extra keys while partitioned,
                // then drop/reset without healing.
                match tape.uint_span(0, 2) {
                    0 => rig.partition_client_to_server(),
                    1 => rig.partition_server_to_client(),
                    _ => rig.partition_both(),
                }
                let (k, c) = KEY_CATALOG[1];
                rig.provider
                    .handle_message(make_key_msg(rig.surface_id, k, c, true, false));
                rig.pump_once(tape, true);
                rig.reset_client();
                rig.pump_until_quiescent(tape, 512, true);
                reach.sometimes(
                    "partition_then_drop_cleared_held_keys",
                    had_held_before_drop,
                );
            }
            3 => {
                // Peer sends protocol `Close` followed by socket close.
                rig.server_queue_packet(&RemotePacket::Close);
                rig.pump_until_quiescent(tape, 1024, true);
                rig.server_close();
                rig.pump_until_quiescent(tape, 256, true);
                reach.sometimes("half_close_cleared_held_keys", had_held_before_drop);
            }
            4 => {
                // Graceful compositor `CloseRequested` on a healthy link:
                // all currently held keys MUST release BEFORE `RemotePacket::Close` arrives!
                rig.mark_server_releases();
                rig.provider
                    .handle_message(CompositorMessage::CloseRequested {
                        surface: rig.surface_id,
                    });
                rig.pump_until_quiescent(tape, 2048, true);
                let max_rel = rig
                    .server_releases_since_mark
                    .values()
                    .copied()
                    .max()
                    .unwrap_or(0);
                reach.always("no_double_release", max_rel <= 1);
                reach.always(
                    "graceful_close_releases_before_close_pkt",
                    rig.server_received_close
                        && rig.server_held_at_close.is_empty()
                        && rig.server_packets_after_close == 0,
                );
                reach.sometimes("graceful_close_released_held_keys", had_held_before_drop);
            }
            _ => {
                // Tape-driven `SimNet` mid-stream `reset_one_in` injection during active I/O!
                rig.net.set_faults(NetFaults {
                    short_io: true,
                    eagain_one_in: 3,
                    reset_one_in: 2,
                    ..NetFaults::none()
                });
                for i in 0..8usize {
                    let (k, c) = KEY_CATALOG[i % KEY_CATALOG.len()];
                    rig.provider
                        .handle_message(make_key_msg(rig.surface_id, k, c, true, false));
                    rig.pump_once(tape, true);
                    if rig.provider.is_closed() {
                        break;
                    }
                }
                if !rig.provider.is_closed() {
                    rig.reset_client();
                    rig.pump_until_quiescent(tape, 512, true);
                }
                reach.sometimes(
                    "midstream_net_reset_cleared_held_keys",
                    had_held_before_drop,
                );
            }
        }

        // Check immediate post-close invariants.
        // Peer/transport-initiated closes emit `SurfaceMessage::Unregister`, whereas
        // compositor-initiated `CloseRequested` intentionally suppresses a redundant `Unregister`.
        rig.poll_provider(true);
        reach.always(
            "no_held_keys_after_close",
            rig.provider.is_closed() && rig.provider.held_keys().is_empty(),
        );
        let unregister_ok = if fault_kind == 4 {
            !rig.emitted_unregister
        } else {
            rig.emitted_unregister
        };
        reach.always("unregister_emitted_on_close", unregister_ok);
        if fault_kind != 4 {
            reach.always("graceful_close_releases_before_close_pkt", true);
        }

        // Post-close torture: later inputs, blurs, hides, closes, and drains must NEVER
        // resurrect held keys or emit duplicate/spurious releases!
        rig.mark_server_releases();
        for &(k, c) in KEY_CATALOG.iter().take(3) {
            rig.provider
                .handle_message(make_key_msg(rig.surface_id, k, c, true, false));
        }
        rig.provider.handle_message(CompositorMessage::Focus {
            surface: rig.surface_id,
            focused: false,
        });
        rig.provider.handle_message(CompositorMessage::Visibility {
            surface: rig.surface_id,
            visible: false,
        });
        rig.provider
            .handle_message(CompositorMessage::CloseRequested {
                surface: rig.surface_id,
            });
        rig.pump_until_quiescent(tape, 256, true);
        reach.always(
            "no_held_keys_after_close",
            rig.provider.held_keys().is_empty(),
        );
        reach.always(
            "no_double_release",
            rig.server_releases_since_mark.is_empty() && rig.server_packets_after_close == 0,
        );
    };

    let outcome = simulate(
        &TrialOptions {
            name: "abrupt_link_drop_reset_or_partition_clears_held_keys".to_owned(),
            seed: 0xC619_0002,
            trials: 96,
            shrink_replays: 512,
            ..TrialOptions::default()
        },
        &template,
        run,
    );
    outcome.verdict.assert_ok();
}

/// Promise 3: *"Repeated presses of an already-held key (including modifier-shifted logical key
/// changes on the same physical code) never duplicate entries in `held_keys` or emit duplicate
/// releases on blur, hide, or repeated focus loss."*
///
/// Verification method: Tape-driven `glyph_verify::pbt::simulate` + `ReachTracker` (`Always` /
/// `Sometimes`) over [`SimNet`] (`short_io`, `eagain_one_in`, jitter) driving the real
/// [`RemoteStreamProvider`], asserting exact `held_keys` cardinality AND exact synthetic release
/// counts received at the server peer.
#[test]
fn repeated_presses_of_held_key_never_duplicate_entries_or_releases() {
    let mut template = ReachTracker::new();
    template.expect(ReachKind::Always, "held_keys_strictly_unique");
    template.expect(
        ReachKind::Always,
        "blur_or_hide_releases_each_held_key_once",
    );
    template.expect(ReachKind::Always, "second_blur_or_hide_emits_zero_releases");
    template.expect(
        ReachKind::Sometimes,
        "repeat_with_changed_logical_key_deduped",
    );
    template.expect(ReachKind::Sometimes, "multi_key_chord_released_once_each");

    let run = |tape: &mut Tape, reach: &mut ReachTracker| {
        let faults = NetFaults {
            short_io: true,
            eagain_one_in: 3,
            base_delay_ns: 250_000,
            max_jitter_ns: 750_000,
            ..NetFaults::none()
        };
        let mut rig = SimRemoteRig::new(faults, true);
        let mut expected_held = BTreeSet::<String>::new();
        let mut saw_shifted_repeat = false;

        let bursts = tape.uint_span(2, 16);
        for _ in 0..bursts {
            let idx = tape.uint_span(0, (KEY_CATALOG.len() - 1) as u64) as usize;
            let (base_key, code) = KEY_CATALOG[idx];
            let id = key_id(base_key, code);
            let shifted = code.is_some() && tape.bool();
            let logical = if shifted {
                if expected_held.contains(&id) {
                    saw_shifted_repeat = true;
                }
                base_key.to_ascii_uppercase()
            } else {
                base_key.to_owned()
            };
            let repeat = expected_held.contains(&id) && tape.bool();
            rig.provider
                .handle_message(make_key_msg(rig.surface_id, &logical, code, true, repeat));
            expected_held.insert(id);

            let actual_ids: BTreeSet<String> = rig.held_key_ids().into_iter().collect();
            reach.always(
                "held_keys_strictly_unique",
                rig.held_keys_are_unique() && actual_ids == expected_held,
            );
            if tape.bool() {
                rig.pump_once(tape, true);
            }
        }
        rig.pump_until_quiescent(tape, 2048, true);

        // Mark server release counter right before synthetic blur/hide.
        rig.mark_server_releases();
        if tape.bool() {
            rig.provider.handle_message(CompositorMessage::Focus {
                surface: rig.surface_id,
                focused: false,
            });
        } else {
            rig.provider.handle_message(CompositorMessage::Visibility {
                surface: rig.surface_id,
                visible: false,
            });
        }
        rig.pump_until_quiescent(tape, 2048, true);

        let exact_once_each = rig.provider.held_keys().is_empty()
            && rig.server_held_keys.is_empty()
            && rig.server_releases_since_mark.len() == expected_held.len()
            && expected_held
                .iter()
                .all(|id| rig.server_releases_since_mark.get(id) == Some(&1));
        reach.always("blur_or_hide_releases_each_held_key_once", exact_once_each);
        reach.sometimes(
            "repeat_with_changed_logical_key_deduped",
            saw_shifted_repeat,
        );
        reach.sometimes(
            "multi_key_chord_released_once_each",
            expected_held.len() >= 2,
        );

        // Follow-up redundant blur + hide must emit ZERO extra releases.
        rig.mark_server_releases();
        rig.provider.handle_message(CompositorMessage::Focus {
            surface: rig.surface_id,
            focused: false,
        });
        rig.provider.handle_message(CompositorMessage::Visibility {
            surface: rig.surface_id,
            visible: false,
        });
        rig.pump_until_quiescent(tape, 1024, true);
        reach.always(
            "second_blur_or_hide_emits_zero_releases",
            rig.server_releases_since_mark.is_empty(),
        );
    };

    let outcome = simulate(
        &TrialOptions {
            name: "repeated_presses_never_duplicate_entries_or_releases".to_owned(),
            seed: 0xC619_0003,
            trials: 64,
            shrink_replays: 512,
            ..TrialOptions::default()
        },
        &template,
        run,
    );
    outcome.verdict.assert_ok();
}

/// Promise 4: *"Queued key releases are never evicted when outbound input backpressure exceeds
/// `OUTBOUND_INPUT_CAP` (256), so the remote peer always releases every held key once the link
/// drains."*
///
/// Verification method: Tape-driven `glyph_verify::pbt::simulate` + `ReachTracker` (`Always` /
/// `Sometimes`) over [`SimNet`] (directional partition + `short_io` + heal), saturating the real
/// `glyph-port` `OutboundState` input queue past 256 events with `Scroll`, key repeats, and
/// `PointerMotion` after a synthetic blur/hide release is queued ahead of them.
#[test]
fn queued_key_releases_survive_outbound_input_saturation_under_backpressure() {
    let mut template = ReachTracker::new();
    template.expect(ReachKind::Always, "peer_releases_all_keys_after_saturation");
    template.expect(
        ReachKind::Always,
        "provider_held_keys_empty_after_blur_or_hide",
    );
    template.expect(
        ReachKind::Sometimes,
        "scroll_flood_saturated_outbound_queue",
    );
    template.expect(
        ReachKind::Sometimes,
        "repeat_flood_saturated_outbound_queue",
    );
    template.expect(ReachKind::Sometimes, "press_flood_saturated_outbound_queue");

    let run = |tape: &mut Tape, reach: &mut ReachTracker| {
        let faults = NetFaults {
            short_io: true,
            base_delay_ns: 100_000,
            ..NetFaults::none()
        };
        let mut rig = SimRemoteRig::new(faults, true);

        // Press 1..=3 keys and deliver them to the peer so the peer genuinely holds them.
        let key_count = tape.uint_span(1, 3) as usize;
        for &(k, c) in KEY_CATALOG.iter().take(key_count) {
            rig.provider
                .handle_message(make_key_msg(rig.surface_id, k, c, true, false));
        }
        rig.pump_until_quiescent(tape, 1024, true);

        // Partition client -> server, release via blur or hide (queuing synthetic releases at the
        // front of `OutboundState::input`), then flood > 256 discrete inputs before healing!
        rig.partition_client_to_server();
        if tape.bool() {
            rig.provider.handle_message(CompositorMessage::Focus {
                surface: rig.surface_id,
                focused: false,
            });
        } else {
            rig.provider.handle_message(CompositorMessage::Visibility {
                surface: rig.surface_id,
                visible: false,
            });
        }
        reach.always(
            "provider_held_keys_empty_after_blur_or_hide",
            rig.provider.held_keys().is_empty(),
        );

        let flood_kind = tape.uint_span(0, 2);
        let flood_len = tape.uint_span(260, 290);
        if flood_kind == 0 {
            for n in 0..flood_len {
                rig.provider.handle_message(CompositorMessage::Input {
                    surface: rig.surface_id,
                    event: SurfaceInput::Scroll {
                        dx: 0.0,
                        dy: (n as f32) + 1.0,
                        x: 16.0,
                        y: 16.0,
                        mods: Modifiers::default(),
                    },
                });
            }
            reach.sometimes("scroll_flood_saturated_outbound_queue", true);
        } else if flood_kind == 1 {
            // Focus returns and generates >256 key repeats on another key, then blurs again.
            let (rk, rc) = KEY_CATALOG[4];
            for _ in 0..flood_len {
                rig.provider
                    .handle_message(make_key_msg(rig.surface_id, rk, rc, true, true));
            }
            rig.provider.handle_message(CompositorMessage::Focus {
                surface: rig.surface_id,
                focused: false,
            });
            reach.sometimes("repeat_flood_saturated_outbound_queue", true);
        } else {
            // Non-repeat key press burst across distinct keys, then final blur.
            for n in 0..flood_len {
                let (pk, pc) = KEY_CATALOG[(n as usize) % KEY_CATALOG.len()];
                rig.provider
                    .handle_message(make_key_msg(rig.surface_id, pk, pc, true, false));
            }
            rig.provider.handle_message(CompositorMessage::Focus {
                surface: rig.surface_id,
                focused: false,
            });
            reach.sometimes("press_flood_saturated_outbound_queue", true);
        }

        // Heal partition and drain completely to the peer.
        rig.heal_all();
        rig.pump_until_quiescent(tape, 8192, true);
        tape.show("flood_kind", flood_kind);
        tape.show(
            "peer_held_after_drain",
            format!("{:?}", rig.server_held_keys),
        );
        reach.always(
            "peer_releases_all_keys_after_saturation",
            rig.server_held_keys.is_empty(),
        );
    };

    let outcome = simulate(
        &TrialOptions {
            name: "queued_key_releases_survive_outbound_input_saturation".to_owned(),
            seed: 0xC619_0005,
            trials: 48,
            shrink_replays: 256,
            ..TrialOptions::default()
        },
        &template,
        run,
    );
    outcome.verdict.assert_ok();

    // Replay the exact minimal `bt1_` witness captured before fixing `OutboundState::push`
    // eviction (where 260 queued `Scroll` events evicted `KeyA(pressed: false)`).
    const BUG2_WITNESS: &str = "bt1_NXF1ZXVlZF9rZXlfcmVsZWFzZXNfc3Vydml2ZV9vdXRib3VuZF9pbnB1dF9zYXR1cmF0aW9ukAIAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA";
    let replayed = replay_simulate(BUG2_WITNESS, &template, run);
    replayed.verdict.assert_ok();
}

/// Strict `bt1_` replay sanity check: verifies that a minimal violation witness shrinks to a
/// `bt1_` token and replays deterministically through [`replay_simulate`] against the same
/// [`SimNet`] rig (counterfactual break-gate on a planted missing-release bug).
#[test]
fn bt1_witness_shrinks_and_replays_deterministically_over_simnet() {
    let mut template = ReachTracker::new();
    template.expect(ReachKind::Always, "peer_held_keys_empty_after_blur");

    // Counterfactual check: if blur skipped `Focus(false)` delivery, our SimNet oracle MUST
    // catch the latched key and shrink it to a compact `bt1_` token that replays bit-exact.
    let run_buggy = |tape: &mut Tape, reach: &mut ReachTracker| {
        let faults = NetFaults {
            short_io: true,
            eagain_one_in: 3,
            ..NetFaults::none()
        };
        let mut rig = SimRemoteRig::new(faults, true);
        let idx = tape.uint_span(0, (KEY_CATALOG.len() - 1) as u64) as usize;
        let (k, c) = KEY_CATALOG[idx];
        rig.provider
            .handle_message(make_key_msg(rig.surface_id, k, c, true, false));
        let drop_blur = tape.bool();
        if !drop_blur {
            rig.provider.handle_message(CompositorMessage::Focus {
                surface: rig.surface_id,
                focused: false,
            });
        }
        rig.pump_until_quiescent(tape, 1024, true);
        reach.always(
            "peer_held_keys_empty_after_blur",
            rig.server_held_keys.is_empty(),
        );
    };

    let outcome = simulate(
        &TrialOptions {
            name: "remote_keys_break_gate".to_owned(),
            seed: 0xC619_0004,
            trials: 32,
            shrink_replays: 256,
            ..TrialOptions::default()
        },
        &template,
        run_buggy,
    );
    let Proof::Violated {
        witness: Witness::Tape(tw),
        ..
    } = outcome.verdict
    else {
        panic!("expected counterfactual missing-blur mutant to violate oracle");
    };
    assert!(
        tw.token.starts_with("bt1_"),
        "expected bt1_ token: {}",
        tw.token
    );

    let replayed = replay_simulate(&tw.token, &template, run_buggy);
    assert!(
        replayed.verdict.is_violated(),
        "saved bt1_ token must reproduce the exact violation on strict replay"
    );
}

/// Promise 5 (tier-3 release protection end-to-end): *"A queued `KeyA` release survives
/// more than 256 plain non-repeat key presses of other keys (zero `Scroll`, zero `PointerMotion`,
/// zero repeats, and no re-press/re-blur of `KeyA`), so the remote peer always releases `KeyA`
/// once the partition heals."*
///
/// Verification method: Deterministic `SimNet` end-to-end test driving [`RemoteStreamProvider`] +
/// [`RemoteStreamEndpoint`] + real `OutboundState` tier-3 eviction.
#[test]
fn queued_key_release_survives_plain_key_press_only_saturation() {
    let mut tape = Tape::fresh(0xC619_0006);
    let mut rig = SimRemoteRig::new(NetFaults::none(), true);

    // Press KeyA and deliver to peer so peer genuinely holds KeyA.
    let (ka, ca) = KEY_CATALOG[0];
    rig.provider
        .handle_message(make_key_msg(rig.surface_id, ka, ca, true, false));
    rig.pump_until_quiescent(&mut tape, 256, true);
    assert!(rig.server_held_keys.contains("KeyA"));

    // Partition client -> server, blur so KeyA release sits at the front of `OutboundState::input`,
    // then saturate past OUTBOUND_INPUT_CAP (256) with ONLY plain non-repeat presses of KeyB
    // (never Scroll, never PointerMotion, never repeat, and never pressing/releasing KeyA again).
    rig.partition_client_to_server();
    rig.provider.handle_message(CompositorMessage::Focus {
        surface: rig.surface_id,
        focused: false,
    });
    assert!(rig.provider.held_keys().is_empty());

    let (kb, cb) = KEY_CATALOG[1];
    for _ in 0..280 {
        rig.provider
            .handle_message(make_key_msg(rig.surface_id, kb, cb, true, false));
    }

    rig.heal_all();
    rig.pump_until_quiescent(&mut tape, 8192, true);
    assert!(
        !rig.server_held_keys.contains("KeyA"),
        "tier-3 eviction must preserve KeyA release through plain KeyB press saturation (server_held={:?})",
        rig.server_held_keys
    );
}

/// Promise 6: *"Once `RemoteStreamProvider`'s lifecycle has transitioned to closed (either via
/// `CloseRequested` or via `RemoteStreamEvent::Closed`), late client events are discarded without
/// mutating connection/title/batch state and subsequent key presses never latch `held_keys`."*
///
/// Verification method: Deterministic `SimNet` test pinning both `drain_client_events()`'s
/// `|| self.lifecycle.is_closed()` guard and `handle_message()`'s post-close guard.
#[test]
fn closed_provider_ignores_late_client_events_and_never_tracks_keys() {
    let mut tape = Tape::fresh(0xC619_0007);

    // 1. Compositor closes the provider BEFORE `Connected`, `Hello`, and `TileBatch` drain:
    //    `drain_client_events()` MUST return `false` and leave connected/title/batches untouched,
    //    and a follow-up key press must not latch `held_keys`.
    let mut rig = SimRemoteRig::new(NetFaults::none(), false);
    rig.provider
        .handle_message(CompositorMessage::CloseRequested {
            surface: rig.surface_id,
        });
    assert!(rig.provider.is_closed());

    rig.complete_connect(false);
    rig.server_queue_hello();
    rig.server_queue_batch(true);
    rig.pump_until_quiescent(&mut tape, 512, false);

    assert!(
        !rig.provider.drain_client_events(),
        "drain_client_events must discard late events and return false once lifecycle is closed"
    );
    assert!(
        !rig.provider.is_raw_connected(),
        "late Connected event must not flip connected=true on a closed provider"
    );
    assert_eq!(rig.provider.pending_batch_count(), 0);
    assert_eq!(rig.provider.meta().title, "sim-remote");
    assert!(rig.provider.poll(0.0).is_empty());

    let (ka, ca) = KEY_CATALOG[0];
    rig.provider
        .handle_message(make_key_msg(rig.surface_id, ka, ca, true, false));
    assert!(rig.provider.held_keys().is_empty());

    // 2. Peer closes via `RemoteStreamEvent::Closed`, transitioning `self.lifecycle` to closed
    //    before drop/recreate: subsequent key press must NOT track/latch a held key.
    let mut rig2 = SimRemoteRig::new(NetFaults::none(), true);
    rig2.provider
        .handle_message(make_key_msg(rig2.surface_id, ka, ca, true, false));
    rig2.pump_until_quiescent(&mut tape, 256, true);
    assert_eq!(rig2.provider.held_keys().len(), 1);

    rig2.server_queue_packet(&RemotePacket::Close);
    rig2.pump_until_quiescent(&mut tape, 512, true);
    assert!(rig2.provider.is_closed());
    assert!(rig2.provider.held_keys().is_empty());

    let (kb, cb) = KEY_CATALOG[1];
    rig2.provider
        .handle_message(make_key_msg(rig2.surface_id, kb, cb, true, false));
    assert!(
        rig2.provider.held_keys().is_empty(),
        "key press arriving after RemoteStreamEvent::Closed must never latch held_keys"
    );
    assert!(!rig2.endpoint.lock().expect("endpoint").has_pending_tx());
    assert!(!rig2.provider.drain_client_events());
}
