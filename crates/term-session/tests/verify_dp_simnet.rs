//! Deterministic network torture & formal verification integration suite combining
//! `glyph-verify` (`Tape`, `pbt`, `ReachTracker`, `SwarmMask`, `break_gate`) with
//! `glyph-sim` (`SimNet`, `SimPoll`, `SimClock`, `NetFaults`) against two real production
//! wire crates:
//!
//! 1. `rmux-dp/1` (`agent-dp-wire`, real production crate under test): `DataFrame`,
//!    `DataFrameOutbox` (`I10` `1+1`), `DataFrameReader`, `PathTelemetry`, `ResetDirection`.
//!    `OutboxShadow` is a test-local reference oracle paired with independent wire-level checks
//!    on `DataFrameReader`'s decoded output (`dp_reset_preserves_started_frame`,
//!    `dp_reset_precedes_later_stream`, `dp_stream_never_evicts_dgram`,
//!    `dp_append_never_overwrites_stream_new`).
//! 2. `g3d-wire` (`termd-client::{frame, cells, InflightWindow}`, real production codecs and
//!    pure sliding-window state machine under test): `FrameDecoder`, `encode_cells` /
//!    `decode_cells` / `peek_flags`, `encode_output` / `parse_output`, `encode_frame_ack` /
//!    `parse_frame_ack`, and `termd_client::InflightWindow`
//!    (`CAPACITY == CELLS_INFLIGHT_WINDOW == 3`).
//!
//! Scope boundary for `g3d-wire`: `termd_client::InflightWindow` owns only the sliding-window
//! arithmetic, saturation, suspend/unsuspend, and reset state machine (`on_send`, `on_ack`,
//! `on_suspend`, `on_unsuspend`, `reset`). The SimNet `CELLS` driver in Section 2 supplies a
//! test-harness protocol schedule (not calling `on_send` on `VIEW`, discarding pre-suspend acks
//! while `suspended`, and batching client `FRAME_ACK`s) to exercise those real wire codecs and
//! `InflightWindow` transitions end-to-end under transport faults. Production `VIEW`
//! non-consumption and pre-suspend ack filtering live in `g3d-termd/src/owner.rs` (covered by
//! `g3d-termd`'s integration suite), and production client `FRAME_ACK` emission lives in
//! `term_session::session::worker::SessionWorker` (covered by `verify_worker.rs`).

#![forbid(unsafe_code)]

use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::io;

use agent_dp_wire::{
    DataFrame, DataFrameError, DataFrameOp, DataFrameOutbox, DataFrameReadStep, DataFrameReader,
    PathTelemetry, ResetDirection, DATA_FRAME_HEADER_LEN, MAX_DATA_FRAME_PAYLOAD, OP_DATAGRAM,
    OP_PATH_TELEMETRY, OP_STREAM_NEW, OP_STREAM_RESET, TELEMETRY_FLAG_CONGESTED,
    TELEMETRY_FLAG_MTU_CHANGED, TELEMETRY_FLAG_STALLED_50MS,
};
use glyph_sim::{Endpoint, Interest, NetFaults, SimAddr, SimClock, SimIoKind, SimNet, SimPoll};
use glyph_verify::break_gate::{assert_all_break, breaks, BreakOptions};
use glyph_verify::model::FailureKind;
use glyph_verify::pbt::{check, simulate, TrialOptions};
use glyph_verify::reach::{swarm_fault_mask, swarm_mask, ReachKind, ReachTracker};
use glyph_verify::tape::{decode_token, encode_token, Tape};
use termd_client::cells::{
    cell_attrs, cells_flags, decode_cells, encode_cells, encode_cells_payload, peek_flags,
    row_flags, CellsError, CellsFrame, CellsHeader, ColorOverrides, ColorSpec, PaletteOverride,
    ScrollShift, WireCell, WireCursorShape, WireHyperlinks, WireLinkSpan, WireRow, WireStyle,
    CELLS_CLUSTER_BASE, CELLS_FLAGS_OFFSET, CELLS_FORMAT_VER, CELLS_HEADER_LEN,
};
use termd_client::frame::{
    encode, encode_frame_ack, encode_output, parse_frame_ack, parse_output, ty, FrameDecoder,
    FrameError, HEADER_LEN,
};
use termd_client::{
    cells_payload_is_full, cells_payload_is_view, InflightWindow, CELLS_INFLIGHT_WINDOW,
};

const CELLS_WINDOW: usize = InflightWindow::CAPACITY as usize;
const _: () = assert!(InflightWindow::CAPACITY == CELLS_INFLIGHT_WINDOW);

/// Explicit upper bound for every single-phase I/O, poll, and decoder drain loop in this suite
/// so a broken reader/writer fails immediately instead of spinning forever.
const MAX_IO_STEPS: usize = 4096;

/// Transport-level write corruption used by the counterfactual wire-decoder gate to confirm real
/// decoders (`DataFrameReader`, `FrameDecoder`, `decode_cells`) catch dropped bytes under
/// `short_io`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum WireFault {
    None,
    /// Silently drops 1 unsent byte whenever `SimNet::send` returns a short write
    /// (`0 < n < buf.len()`).
    DropByteUnderShortIo,
}

// ── SimNet I/O adapters (uses glyph_verify's `sim` feature ChoiceSource impl for Tape) ──────────

fn simnet_send_io(
    net: &mut SimNet,
    fd: i32,
    buf: &[u8],
    now_ns: u64,
    tape: &mut Tape,
) -> io::Result<usize> {
    net.send(fd, buf, now_ns, tape).map_err(io::Error::from)
}

fn simnet_recv_io(
    net: &mut SimNet,
    fd: i32,
    dst: &mut [u8],
    now_ns: u64,
    tape: &mut Tape,
) -> io::Result<usize> {
    let chunk = net
        .recv(fd, dst.len(), now_ns, tape)
        .map_err(io::Error::from)?;
    debug_assert!(chunk.len() <= dst.len());
    dst[..chunk.len()].copy_from_slice(&chunk);
    Ok(chunk.len())
}

struct ConnectedPair {
    writer_fd: i32,
    reader_fd: i32,
    writer_ep: Endpoint,
    reader_ep: Endpoint,
}

/// Establish a non-blocking IPv4 loopback stream connection via `listen`/`connect`/`accept`,
/// returning both FDs and their exact `Endpoint`s for directional/symmetric partitioning.
fn setup_ipv4_pair(net: &mut SimNet, clock: &SimClock, tape: &mut Tape) -> ConnectedPair {
    let saved_faults = net.faults();
    net.set_faults(NetFaults::none());
    let listener = net
        .listen(SimAddr::loopback_v4(0), 16)
        .expect("listen loopback");
    let listen_addr = net.local_addr(listener).expect("listener local_addr");
    let writer_fd = net
        .connect(listen_addr, clock.now_ns(), tape)
        .expect("connect loopback");
    let reader_fd = net
        .accept(listener, true, clock.now_ns(), tape)
        .expect("accept loopback");
    net.set_nonblocking(writer_fd, true)
        .expect("writer nonblocking");
    net.set_nonblocking(reader_fd, true)
        .expect("reader nonblocking");
    net.close(listener, clock.now_ns()).expect("close listener");

    let writer_port = net.local_addr(writer_fd).expect("writer addr").port();
    let reader_port = net.local_addr(reader_fd).expect("reader addr").port();
    net.set_faults(saved_faults);
    ConnectedPair {
        writer_fd,
        reader_fd,
        writer_ep: Endpoint::loopback(writer_port),
        reader_ep: Endpoint::loopback(reader_port),
    }
}

struct LocalPair {
    daemon_fd: i32,
    client_fd: i32,
    daemon_name: String,
    client_name: String,
}

/// Establish a non-blocking full-duplex local stream socketpair with endpoint names for
/// directional/symmetric local partitioning.
fn setup_local_pair(net: &mut SimNet) -> LocalPair {
    let (daemon_fd, client_fd) = net.socketpair(true);
    let daemon_name = match net.local_addr(daemon_fd).expect("daemon local_addr") {
        SimAddr::Local(name) => name,
        other => panic!("expected Local addr, got {other:?}"),
    };
    let client_name = match net.local_addr(client_fd).expect("client local_addr") {
        SimAddr::Local(name) => name,
        other => panic!("expected Local addr, got {other:?}"),
    };
    LocalPair {
        daemon_fd,
        client_fd,
        daemon_name,
        client_name,
    }
}

// ── Section 1: rmux-dp/1 agent-dp-wire I10 Outbox + SimNet harness ──────────────────────────────

const DP_FRAME_TAG_LEN: usize = 8;

fn dp_frame_seq_id(frame: &DataFrame) -> Option<u64> {
    match frame {
        DataFrame::Datagram(p) | DataFrame::StreamNew(p) | DataFrame::StreamAppend(p) => {
            let bytes: [u8; 8] = p.get(..DP_FRAME_TAG_LEN)?.try_into().ok()?;
            Some(u64::from_le_bytes(bytes))
        }
        DataFrame::StreamReset { error_code, .. } => Some(u64::from(*error_code)),
        DataFrame::PathTelemetry(t) => Some(u64::from(t.srtt_us)),
    }
}

fn gen_dp_frame(tape: &mut Tape, op_kind: u8, seq_id: u64) -> DataFrame {
    match op_kind {
        0 => {
            let extra = tape.uint_span(4, 56) as usize;
            let mut payload = Vec::with_capacity(DP_FRAME_TAG_LEN + extra);
            payload.extend_from_slice(&seq_id.to_le_bytes());
            for i in 0..extra {
                payload.push(((seq_id as usize).wrapping_add(i * 17) & 0xff) as u8);
            }
            DataFrame::StreamNew(payload)
        }
        1 => {
            let extra = tape.uint_span(4, 48) as usize;
            let mut payload = Vec::with_capacity(DP_FRAME_TAG_LEN + extra);
            payload.extend_from_slice(&seq_id.to_le_bytes());
            for i in 0..extra {
                payload.push(((seq_id as usize).wrapping_mul(31).wrapping_add(i) & 0xff) as u8);
            }
            DataFrame::StreamAppend(payload)
        }
        2 => {
            let extra = tape.uint_span(4, 40) as usize;
            let mut payload = Vec::with_capacity(DP_FRAME_TAG_LEN + extra);
            payload.extend_from_slice(&seq_id.to_le_bytes());
            for i in 0..extra {
                payload.push(((seq_id as usize) ^ (i * 13)) as u8);
            }
            DataFrame::Datagram(payload)
        }
        3 => {
            let direction = match tape.pick(3) {
                0 => ResetDirection::Both,
                1 => ResetDirection::Inbound,
                _ => ResetDirection::Outbound,
            };
            DataFrame::StreamReset {
                direction,
                error_code: seq_id as u32,
            }
        }
        _ => {
            let flag_bits = tape.pick(8) as u32;
            let mut flags = 0u32;
            if flag_bits & 1 != 0 {
                flags |= TELEMETRY_FLAG_STALLED_50MS;
            }
            if flag_bits & 2 != 0 {
                flags |= TELEMETRY_FLAG_CONGESTED;
            }
            if flag_bits & 4 != 0 {
                flags |= TELEMETRY_FLAG_MTU_CHANGED;
            }
            DataFrame::PathTelemetry(PathTelemetry {
                srtt_us: seq_id as u32,
                cwnd_bytes: 32_768 + (tape.pick(16) as u32) * 4096,
                lost_packets: tape.pick(32) as u32,
                max_datagram_payload: 1200 - (tape.pick(4) as u16) * 64,
                tx_queue_age_ms: tape.pick(120) as u16,
                flags,
                pacing_rate_kbps: 1000 + (tape.pick(64) as u32) * 500,
            })
        }
    }
}

#[derive(Clone, Debug)]
struct ShadowActive {
    seq_id: u64,
    frame: DataFrame,
    wire: Vec<u8>,
    written: usize,
}

/// Test-local step-by-step reference shadow of `DataFrameOutbox`'s `1+1` priority/eviction
/// rules, paired with independent wire-level properties verified directly on `DataFrameReader`'s
/// decoded frames (`dp_reset_preserves_started_frame`, `dp_reset_precedes_later_stream`,
/// `dp_stream_never_evicts_dgram`, `dp_append_never_overwrites_stream_new`).
#[derive(Default)]
struct OutboxShadow {
    active: Option<ShadowActive>,
    pending_reset: Option<(u64, DataFrame, Vec<u8>)>,
    pending_outbound_reset: Option<(u64, DataFrame, Vec<u8>)>,
    pending_telemetry: Option<(u64, DataFrame, Vec<u8>)>,
    pending_datagram: Option<(u64, DataFrame, Vec<u8>)>,
    pending_stream: Option<(u64, DataFrame, Vec<u8>)>,
    last_promoted_datagram: bool,
    evicted_count: u64,
    pushed: BTreeMap<u64, DataFrame>,
    sent_frames: Vec<DataFrame>,
    evicted_ids: BTreeSet<u64>,
    started_during_reset: Vec<(u64, u64)>,
    reset_barriers: Vec<u64>,
}

impl OutboxShadow {
    fn has_pending(&self) -> bool {
        self.active.is_some()
            || self.pending_reset.is_some()
            || self.pending_outbound_reset.is_some()
            || self.pending_telemetry.is_some()
            || self.pending_datagram.is_some()
            || self.pending_stream.is_some()
    }

    fn active_is_evictable_stream(&self) -> bool {
        self.active.as_ref().is_some_and(|a| {
            a.written == 0
                && matches!(
                    a.frame.op(),
                    DataFrameOp::StreamNew | DataFrameOp::StreamAppend
                )
        })
    }

    fn push(&mut self, seq_id: u64, frame: &DataFrame) {
        let wire = frame.encode_wire().expect("valid DataFrame");
        self.pushed.insert(seq_id, frame.clone());
        match frame {
            DataFrame::StreamReset { direction, .. } => {
                if *direction == ResetDirection::Outbound {
                    self.pending_outbound_reset = Some((seq_id, frame.clone(), wire));
                } else {
                    if let Some(a) = &self.active {
                        if a.written > 0 {
                            self.started_during_reset.push((a.seq_id, seq_id));
                        }
                    }
                    if self.active_is_evictable_stream() {
                        if let Some(ev) = self.active.take() {
                            self.evicted_ids.insert(ev.seq_id);
                            self.evicted_count += 1;
                        }
                    }
                    if let Some((ev_id, _, _)) = self.pending_stream.take() {
                        self.evicted_ids.insert(ev_id);
                        self.evicted_count += 1;
                    }
                    self.reset_barriers.push(seq_id);
                    self.pending_reset = Some((seq_id, frame.clone(), wire));
                }
            }
            DataFrame::PathTelemetry(_) => {
                if !self.has_pending() {
                    self.active = Some(ShadowActive {
                        seq_id,
                        frame: frame.clone(),
                        wire,
                        written: 0,
                    });
                } else {
                    self.pending_telemetry = Some((seq_id, frame.clone(), wire));
                }
            }
            DataFrame::StreamNew(_) => {
                if self.active_is_evictable_stream() {
                    if let Some(ev) = self.active.take() {
                        self.evicted_ids.insert(ev.seq_id);
                        self.evicted_count += 1;
                    }
                }
                if self.active.is_none()
                    && self.pending_reset.is_none()
                    && self.pending_outbound_reset.is_none()
                    && self.pending_telemetry.is_none()
                    && self.pending_datagram.is_none()
                {
                    if let Some((ev_id, _, _)) = self.pending_stream.take() {
                        self.evicted_ids.insert(ev_id);
                        self.evicted_count += 1;
                    }
                    self.active = Some(ShadowActive {
                        seq_id,
                        frame: frame.clone(),
                        wire,
                        written: 0,
                    });
                } else if let Some((ev_id, _, _)) =
                    self.pending_stream.replace((seq_id, frame.clone(), wire))
                {
                    self.evicted_ids.insert(ev_id);
                    self.evicted_count += 1;
                }
            }
            DataFrame::StreamAppend(_) => {
                if !self.has_pending() {
                    self.active = Some(ShadowActive {
                        seq_id,
                        frame: frame.clone(),
                        wire,
                        written: 0,
                    });
                } else if self
                    .pending_stream
                    .as_ref()
                    .is_some_and(|(_, f, _)| f.op() == DataFrameOp::StreamNew)
                {
                    self.evicted_ids.insert(seq_id);
                    self.evicted_count += 1;
                } else if let Some((ev_id, _, _)) =
                    self.pending_stream.replace((seq_id, frame.clone(), wire))
                {
                    self.evicted_ids.insert(ev_id);
                    self.evicted_count += 1;
                }
            }
            DataFrame::Datagram(_) => {
                if !self.has_pending() {
                    self.active = Some(ShadowActive {
                        seq_id,
                        frame: frame.clone(),
                        wire,
                        written: 0,
                    });
                } else if let Some((ev_id, _, _)) =
                    self.pending_datagram.replace((seq_id, frame.clone(), wire))
                {
                    self.evicted_ids.insert(ev_id);
                    self.evicted_count += 1;
                }
            }
        }
    }

    fn promote_next(&mut self) -> bool {
        if self.active.is_some() {
            return true;
        }
        if let Some((seq_id, frame, wire)) = self.pending_reset.take() {
            self.active = Some(ShadowActive {
                seq_id,
                frame,
                wire,
                written: 0,
            });
            return true;
        }
        if let Some((seq_id, frame, wire)) = self.pending_outbound_reset.take() {
            self.active = Some(ShadowActive {
                seq_id,
                frame,
                wire,
                written: 0,
            });
            return true;
        }
        if let Some((seq_id, frame, wire)) = self.pending_telemetry.take() {
            self.active = Some(ShadowActive {
                seq_id,
                frame,
                wire,
                written: 0,
            });
            return true;
        }
        let take_dgram = match (
            self.pending_datagram.is_some(),
            self.pending_stream.is_some(),
        ) {
            (true, true) => !self.last_promoted_datagram,
            (true, false) => true,
            (false, true) => false,
            (false, false) => return false,
        };
        if take_dgram {
            self.last_promoted_datagram = true;
            if let Some((seq_id, frame, wire)) = self.pending_datagram.take() {
                self.active = Some(ShadowActive {
                    seq_id,
                    frame,
                    wire,
                    written: 0,
                });
            }
        } else {
            self.last_promoted_datagram = false;
            if let Some((seq_id, frame, wire)) = self.pending_stream.take() {
                self.active = Some(ShadowActive {
                    seq_id,
                    frame,
                    wire,
                    written: 0,
                });
            }
        }
        self.active.is_some()
    }

    fn observe_tx_slice(&mut self, slice: &[u8], reach: &mut ReachTracker) {
        let promoted = self.promote_next();
        reach.always("dp_shadow_active_on_tx", promoted);
        let Some(active) = self.active.as_mut() else {
            return;
        };
        let end = active.written + slice.len();
        let exact = end <= active.wire.len() && &active.wire[active.written..end] == slice;
        reach.always("dp_wire_integrity", exact);
        active.written = end;
        if active.written > 0 && active.written < DATA_FRAME_HEADER_LEN {
            reach.sometimes("short_io_split_mid_header", true);
        } else if active.written > DATA_FRAME_HEADER_LEN && active.written < active.wire.len() {
            reach.sometimes("short_io_split_mid_payload", true);
        }
        if active.written == active.wire.len() {
            if let Some(done) = self.active.take() {
                self.sent_frames.push(done.frame);
            }
        }
    }

    fn is_mid_frame(&self) -> bool {
        self.active
            .as_ref()
            .is_some_and(|a| a.written > 0 && a.written < a.wire.len())
    }
}

fn register_dp_reach_expectations(rt: &mut ReachTracker) {
    for name in [
        "outbox_evicted_matches_model",
        "outbox_has_pending_matches_model",
        "outbox_pending_data_empty_matches_model",
        "dp_shadow_active_on_tx",
        "dp_wire_integrity",
        "dp_no_decode_error",
        "dp_exact_frame_sequence",
        "dp_no_evicted_frame_decoded",
        "dp_reset_preserves_started_frame",
        "dp_reset_precedes_later_stream",
        "dp_dgram_never_evicts_stream",
        "dp_stream_never_evicts_dgram",
        "dp_append_never_overwrites_stream_new",
        "dp_drain_complete",
    ] {
        rt.expect(ReachKind::Always, name);
    }
    for name in [
        "short_io_split_mid_header",
        "short_io_split_mid_payload",
        "rx_short_io_split",
        "eagain_mid_frame",
        "partition_then_heal",
        "dp_all_faults_combined",
        "unstarted_stream_new_evicted",
        "reset_evicts_pending_stream",
        "reset_pushed_while_frame_in_progress",
        "reset_precedes_later_stream_on_wire",
        "dgram_pushed_while_stream_pending",
        "stream_pushed_while_dgram_pending",
        "append_blocked_by_unstarted_stream_new",
        "telemetry_piggybacked",
        "outbound_reset_isolated",
    ] {
        rt.expect(ReachKind::Sometimes, name);
    }
}

fn run_dp_simnet_trial(tape: &mut Tape, reach: &mut ReachTracker, fault: WireFault) -> bool {
    let op_mask = swarm_mask(tape, 5);
    let fault_mask = if fault == WireFault::None {
        swarm_fault_mask(tape, 4)
    } else {
        // Force short_io + eagain on counterfactual runs so the dropped byte triggers rapidly.
        glyph_verify::reach::SwarmMask::from_bits(0b0011, 4)
    };

    let faults = NetFaults {
        short_io: fault_mask.enabled(0),
        eagain_one_in: if fault_mask.enabled(1) { 3 } else { 0 },
        base_delay_ns: if fault_mask.enabled(2) { 1_000_000 } else { 0 },
        max_jitter_ns: if fault_mask.enabled(2) { 5_000_000 } else { 0 },
        ..NetFaults::none()
    };
    let partitions_enabled = fault_mask.enabled(3);
    if fault_mask.bits() == 0b1111 {
        reach.sometimes("dp_all_faults_combined", true);
    }

    let mut clock = SimClock::new();
    let mut net = SimNet::new();
    let pair = setup_ipv4_pair(&mut net, &clock, tape);
    net.set_faults(faults);

    let poller = SimPoll::new(&mut net);
    poller
        .register(&mut net, pair.writer_fd, Interest::WRITABLE.edge())
        .expect("register writer");
    poller
        .register(&mut net, pair.reader_fd, Interest::READABLE.edge())
        .expect("register reader");

    let mut outbox = DataFrameOutbox::new();
    let mut shadow = OutboxShadow::default();
    let mut reader = DataFrameReader::new();
    let mut decoded_frames: Vec<DataFrame> = Vec::new();
    let mut next_seq_id: u64 = 1;
    let mut active_partition = false;
    let mut saw_partition_with_traffic = false;
    // Direct wire-level preservation sets checked against decoded_frames from DataFrameReader.
    let mut dgrams_survived_stream_push: BTreeSet<u64> = BTreeSet::new();
    let mut stream_news_survived_append: BTreeSet<u64> = BTreeSet::new();

    let steps = tape.uint_span(24, 72) as usize;
    let mut decode_failed = false;

    for _ in 0..steps {
        let action = tape.pick(100);
        if action < 52 {
            // Push a new DataFrame chosen from this trial's Groce SwarmMask.
            let op_kind = op_mask.pick_enabled(tape).unwrap_or(0);
            let seq_id = next_seq_id;
            next_seq_id += 1;
            let frame = gen_dp_frame(tape, op_kind, seq_id);

            let had_pending_stream = shadow
                .pending_stream
                .as_ref()
                .map(|(id, f, _)| (*id, f.op()));
            let had_pending_dgram = shadow.pending_datagram.as_ref().map(|(id, _, _)| *id);
            let had_unstarted_stream_active = shadow
                .active
                .as_ref()
                .filter(|a| {
                    a.written == 0
                        && matches!(
                            a.frame.op(),
                            DataFrameOp::StreamNew | DataFrameOp::StreamAppend
                        )
                })
                .map(|a| (a.seq_id, a.frame.op()));
            let had_started_active = shadow
                .active
                .as_ref()
                .filter(|a| a.written > 0)
                .map(|a| a.seq_id);
            let evicted_before = outbox.evicted_count();

            outbox.push(&frame).expect("valid DataFrame push");
            shadow.push(seq_id, &frame);

            reach.always(
                "outbox_evicted_matches_model",
                outbox.evicted_count() == shadow.evicted_count,
            );
            reach.always(
                "outbox_has_pending_matches_model",
                outbox.has_pending() == shadow.has_pending(),
            );
            reach.always(
                "outbox_pending_data_empty_matches_model",
                outbox.pending_data_is_empty() == shadow.pending_stream.is_none(),
            );

            match &frame {
                DataFrame::Datagram(_) => {
                    if let Some(prev_dg) = had_pending_dgram {
                        // A newer Datagram legitimately supersedes an unstarted pending Datagram.
                        dgrams_survived_stream_push.remove(&prev_dg);
                    }
                    if had_pending_stream.is_some() {
                        reach.sometimes("dgram_pushed_while_stream_pending", true);
                        reach.always(
                            "dp_dgram_never_evicts_stream",
                            !outbox.pending_data_is_empty()
                                && (had_pending_dgram.is_some()
                                    || outbox.evicted_count() == evicted_before),
                        );
                    }
                }
                DataFrame::StreamNew(_) => {
                    if let Some((prev_id, _)) = had_pending_stream {
                        stream_news_survived_append.remove(&prev_id);
                    }
                    if let Some((prev_id, _)) = had_unstarted_stream_active {
                        stream_news_survived_append.remove(&prev_id);
                    }
                    if let Some(dg_id) = had_pending_dgram {
                        reach.sometimes("stream_pushed_while_dgram_pending", true);
                        dgrams_survived_stream_push.insert(dg_id);
                    }
                    if matches!(had_pending_stream, Some((_, DataFrameOp::StreamNew)))
                        || matches!(
                            had_unstarted_stream_active,
                            Some((_, DataFrameOp::StreamNew))
                        )
                    {
                        reach.sometimes("unstarted_stream_new_evicted", true);
                    }
                }
                DataFrame::StreamAppend(_) => {
                    if let Some(dg_id) = had_pending_dgram {
                        reach.sometimes("stream_pushed_while_dgram_pending", true);
                        dgrams_survived_stream_push.insert(dg_id);
                    }
                    if let Some((sn_id, DataFrameOp::StreamNew)) = had_pending_stream {
                        reach.sometimes("append_blocked_by_unstarted_stream_new", true);
                        stream_news_survived_append.insert(sn_id);
                        reach.always(
                            "dp_append_never_overwrites_stream_new",
                            !outbox.pending_data_is_empty()
                                && outbox.evicted_count() == evicted_before + 1,
                        );
                    }
                }
                DataFrame::StreamReset {
                    direction: ResetDirection::Both | ResetDirection::Inbound,
                    ..
                } => {
                    if let Some((prev_id, _)) = had_pending_stream {
                        stream_news_survived_append.remove(&prev_id);
                    }
                    if let Some((prev_id, _)) = had_unstarted_stream_active {
                        stream_news_survived_append.remove(&prev_id);
                    }
                    if had_started_active.is_some() {
                        reach.sometimes("reset_pushed_while_frame_in_progress", true);
                    }
                    if had_pending_stream.is_some() {
                        reach.sometimes("reset_evicts_pending_stream", true);
                    }
                    if matches!(had_pending_stream, Some((_, DataFrameOp::StreamNew)))
                        || matches!(
                            had_unstarted_stream_active,
                            Some((_, DataFrameOp::StreamNew))
                        )
                    {
                        reach.sometimes("unstarted_stream_new_evicted", true);
                    }
                }
                DataFrame::StreamReset {
                    direction: ResetDirection::Outbound,
                    ..
                } => {
                    if had_pending_stream.is_some() {
                        reach.sometimes("outbound_reset_isolated", true);
                        reach.always(
                            "dp_dgram_never_evicts_stream",
                            !outbox.pending_data_is_empty(),
                        );
                    }
                }
                DataFrame::PathTelemetry(_) => {
                    reach.sometimes("telemetry_piggybacked", true);
                }
            }
        } else if action < 74 {
            // Partial non-blocking flush into SimNet.
            let now = clock.now_ns();
            let res = outbox.flush_with(|buf| {
                let promoted = shadow.promote_next();
                reach.always("dp_shadow_active_on_tx", promoted);
                match simnet_send_io(&mut net, pair.writer_fd, buf, now, tape) {
                    Ok(n) => {
                        if fault == WireFault::DropByteUnderShortIo && n > 0 && n < buf.len() {
                            // Counterfactual wire fault: advance caller past 1 unsent byte.
                            shadow.observe_tx_slice(&buf[..n + 1], reach);
                            return Ok(n + 1);
                        }
                        shadow.observe_tx_slice(&buf[..n], reach);
                        Ok(n)
                    }
                    Err(e) if e.kind() == io::ErrorKind::WouldBlock => {
                        if shadow.is_mid_frame() {
                            reach.sometimes("eagain_mid_frame", true);
                        }
                        Err(e)
                    }
                    Err(e) => Err(e),
                }
            });
            reach.always("dp_wire_integrity", res.is_ok());
            if active_partition && net.in_flight_count() > 0 {
                saw_partition_with_traffic = true;
            }
        } else if action < 88 {
            // Incremental non-blocking read from SimNet via DataFrameReader.
            let now = clock.now_ns();
            for _ in 0..4 {
                match reader.try_read_with(|dst| {
                    let res = simnet_recv_io(&mut net, pair.reader_fd, dst, now, tape);
                    if let Ok(n) = res {
                        if n > 0 && n < dst.len() {
                            reach.sometimes("rx_short_io_split", true);
                        }
                    }
                    res
                }) {
                    Ok(DataFrameReadStep::Frame(frame)) => {
                        decoded_frames.push(frame);
                    }
                    Ok(DataFrameReadStep::WouldBlock | DataFrameReadStep::Eof) => break,
                    Err(_) => {
                        decode_failed = true;
                        reach.always("dp_wire_integrity", false);
                        reach.always("dp_no_decode_error", false);
                        break;
                    }
                }
            }
        } else if action < 94 {
            // Advance virtual clock via SimPoll (zero wall-clock sleep).
            let step_ns = tape.uint_span(500_000, 6_000_000);
            let _ = poller.poll(&mut net, &mut clock, Some(step_ns));
        } else if partitions_enabled {
            // Toggle directional or symmetric partition mid-stream.
            if active_partition {
                net.heal_all();
                active_partition = false;
                if saw_partition_with_traffic {
                    reach.sometimes("partition_then_heal", true);
                }
            } else {
                match tape.pick(3) {
                    0 => net.partition(pair.writer_ep, pair.reader_ep),
                    1 => net.partition(pair.reader_ep, pair.writer_ep),
                    _ => net.partition_both(pair.writer_ep, pair.reader_ep),
                }
                active_partition = true;
                if net.in_flight_count() > 0 || outbox.has_pending() {
                    saw_partition_with_traffic = true;
                }
            }
        }

        if decode_failed || reach.failed() {
            return false;
        }
    }

    // Heal any remaining partition and drain completely using SimPoll + SimClock until EOF.
    if active_partition {
        net.heal_all();
        if saw_partition_with_traffic {
            reach.sometimes("partition_then_heal", true);
        }
    }

    let mut shutdown_sent = false;
    let mut saw_clean_eof = false;
    for _ in 0..4096 {
        if outbox.has_pending() {
            let now = clock.now_ns();
            let res = outbox.flush_with(|buf| {
                let promoted = shadow.promote_next();
                reach.always("dp_shadow_active_on_tx", promoted);
                match simnet_send_io(&mut net, pair.writer_fd, buf, now, tape) {
                    Ok(n) => {
                        if fault == WireFault::DropByteUnderShortIo && n > 0 && n < buf.len() {
                            shadow.observe_tx_slice(&buf[..n + 1], reach);
                            return Ok(n + 1);
                        }
                        shadow.observe_tx_slice(&buf[..n], reach);
                        Ok(n)
                    }
                    Err(e) if e.kind() == io::ErrorKind::WouldBlock => {
                        if shadow.is_mid_frame() {
                            reach.sometimes("eagain_mid_frame", true);
                        }
                        Err(e)
                    }
                    Err(e) => Err(e),
                }
            });
            reach.always("dp_wire_integrity", res.is_ok());
            if res.is_err() {
                break;
            }
        } else if !shutdown_sent {
            net.shutdown_write(pair.writer_fd, clock.now_ns(), tape)
                .expect("shutdown_write");
            shutdown_sent = true;
        }

        let events = poller
            .poll(&mut net, &mut clock, Some(10_000_000))
            .expect("poll");
        let reader_notified = events
            .iter()
            .any(|e| e.fd == pair.reader_fd && (e.ready.readable || e.ready.hangup));
        let reader_buffered = net
            .readable_bytes(pair.reader_fd, clock.now_ns())
            .expect("readable_bytes")
            > 0;

        if reader_notified || reader_buffered || shutdown_sent {
            let now = clock.now_ns();
            let mut settled = false;
            for _ in 0..MAX_IO_STEPS {
                match reader
                    .try_read_with(|dst| simnet_recv_io(&mut net, pair.reader_fd, dst, now, tape))
                {
                    Ok(DataFrameReadStep::Frame(frame)) => {
                        decoded_frames.push(frame);
                    }
                    Ok(DataFrameReadStep::WouldBlock) => {
                        settled = true;
                        break;
                    }
                    Ok(DataFrameReadStep::Eof) => {
                        saw_clean_eof = true;
                        settled = true;
                        break;
                    }
                    Err(_) => {
                        decode_failed = true;
                        reach.always("dp_wire_integrity", false);
                        reach.always("dp_no_decode_error", false);
                        settled = true;
                        break;
                    }
                }
            }
            assert!(
                settled,
                "run_dp_simnet_trial: DataFrameReader drain exceeded {MAX_IO_STEPS} steps without WouldBlock/Eof/Err"
            );
            if saw_clean_eof || decode_failed {
                break;
            }
        }
    }

    reach.always("dp_no_decode_error", !decode_failed);
    if decode_failed {
        return false;
    }

    let drain_ok = !outbox.has_pending()
        && saw_clean_eof
        && net.in_flight_count() == 0
        && net
            .readable_bytes(pair.reader_fd, clock.now_ns())
            .unwrap_or(usize::MAX)
            == 0;
    reach.always("dp_drain_complete", drain_ok);
    reach.always(
        "dp_exact_frame_sequence",
        decoded_frames == shadow.sent_frames,
    );

    // Independent wire-level I10 invariant checks on decoded_frames.
    let mut pos_by_id: BTreeMap<u64, usize> = BTreeMap::new();
    let mut all_valid = true;
    for (idx, frame) in decoded_frames.iter().enumerate() {
        let Some(id) = dp_frame_seq_id(frame) else {
            all_valid = false;
            break;
        };
        if shadow.pushed.get(&id) != Some(frame) || pos_by_id.insert(id, idx).is_some() {
            all_valid = false;
            break;
        }
        if shadow.evicted_ids.contains(&id) {
            reach.always("dp_no_evicted_frame_decoded", false);
            return false;
        }
    }
    reach.always("dp_wire_integrity", all_valid);
    reach.always("dp_no_evicted_frame_decoded", true);

    // Every frame already started (offset > 0) when a StreamReset(Both|Inbound) was pushed MUST
    // arrive intact and strictly BEFORE any reset at or after that barrier.
    let mut started_preserved = true;
    for &(started_id, reset_id) in &shadow.started_during_reset {
        let Some(&started_pos) = pos_by_id.get(&started_id) else {
            started_preserved = false;
            break;
        };
        let first_reset_after = decoded_frames.iter().enumerate().find_map(|(pos, f)| {
            matches!(
                f,
                DataFrame::StreamReset {
                    direction: ResetDirection::Both | ResetDirection::Inbound,
                    ..
                }
            )
            .then(|| dp_frame_seq_id(f).filter(|&id| id >= reset_id).map(|_| pos))
            .flatten()
        });
        if first_reset_after.is_none_or(|rpos| rpos <= started_pos) {
            started_preserved = false;
            break;
        }
    }
    reach.always("dp_reset_preserves_started_frame", started_preserved);

    // Every StreamNew/StreamAppend decoded with id > reset_barrier MUST appear strictly AFTER an
    // Inbound/Both StreamReset whose id lies in [reset_barrier, stream_id).
    let mut reset_ordering_ok = true;
    for &barrier_id in &shadow.reset_barriers {
        for (spos, frame) in decoded_frames.iter().enumerate() {
            if !matches!(frame, DataFrame::StreamNew(_) | DataFrame::StreamAppend(_)) {
                continue;
            }
            let Some(sid) = dp_frame_seq_id(frame) else {
                reset_ordering_ok = false;
                break;
            };
            if sid <= barrier_id {
                continue;
            }
            let preceded_by_reset = decoded_frames[..spos].iter().any(|prior| {
                matches!(
                    prior,
                    DataFrame::StreamReset {
                        direction: ResetDirection::Both | ResetDirection::Inbound,
                        ..
                    }
                ) && dp_frame_seq_id(prior).is_some_and(|rid| rid >= barrier_id && rid < sid)
            });
            if !preceded_by_reset {
                reset_ordering_ok = false;
                break;
            }
            reach.sometimes("reset_precedes_later_stream_on_wire", true);
        }
    }
    reach.always("dp_reset_precedes_later_stream", reset_ordering_ok);

    // Direct wire-level verification on decoded_frames: every non-superseded Datagram that
    // coexisted with a StreamNew/StreamAppend push, and every non-superseded StreamNew that
    // blocked a StreamAppend, actually arrived intact at DataFrameReader!
    for dg_id in dgrams_survived_stream_push {
        reach.always(
            "dp_stream_never_evicts_dgram",
            pos_by_id.contains_key(&dg_id),
        );
    }
    for sn_id in stream_news_survived_append {
        reach.always(
            "dp_append_never_overwrites_stream_new",
            pos_by_id.contains_key(&sn_id),
        );
    }

    !reach.failed()
}

// ── Section 2: g3d-wire CELLS (0x86) + FRAME_ACK (0x04) + real InflightWindow SimNet harness ───
//
// Production code exercised here: `termd_client::frame::{FrameDecoder, encode_frame_ack,
// parse_frame_ack, encode_output, parse_output}`, `termd_client::cells::{encode_cells,
// decode_cells, peek_flags}`, `termd_client::{cells_payload_is_full, cells_payload_is_view}`, and
// `termd_client::InflightWindow` (`CAPACITY == CELLS_INFLIGHT_WINDOW == 3`), which owns the pure
// sliding-window arithmetic, saturation, suspend/unsuspend, and reset state machine.
//
// Harness-modeled protocol schedule: the SimNet loop below models `g3d-termd`'s daemon side
// (not calling `on_send` for `VIEW` replies, discarding pre-suspend acks while `suspended`) and
// client `FRAME_ACK` batching solely to drive the real wire codecs and `InflightWindow` over
// faulty `SimNet` + `SimPoll`. Production `VIEW` non-consumption and pre-suspend ack filtering
// live in `g3d-termd/src/owner.rs` (covered by `g3d-termd`'s integration suite), and production
// client `FRAME_ACK` emission lives in `SessionWorker` (covered by `verify_worker.rs`).

const SAMPLE_WIDE_CHARS: [char; 4] = ['漢', '字', '🚀', '⚡'];
const SAMPLE_CLUSTERS: [&str; 4] = ["e\u{0301}", "a\u{0308}", "👍\u{1f3fd}", "o\u{0302}"];
const SAMPLE_URIS: [&str; 3] = [
    "https://example.invalid/term/a",
    "https://example.invalid/term/b",
    "file:///work/demo.rs",
];

fn gen_color_spec(tape: &mut Tape, allow_palette: bool) -> ColorSpec {
    let variants = if allow_palette { 3 } else { 2 };
    match tape.pick(variants) {
        0 => ColorSpec::Default,
        1 => ColorSpec::Rgb(
            tape.pick(256) as u8,
            tape.pick(256) as u8,
            tape.pick(256) as u8,
        ),
        _ => ColorSpec::Palette(tape.pick(256) as u8),
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum CellsKind {
    Full,
    Delta,
    View,
}

fn gen_cells_frame(
    tape: &mut Tape,
    kind: CellsKind,
    seq: u64,
    frame_id: u64,
    cols: u16,
    rows: u16,
    reach: &mut ReachTracker,
) -> CellsFrame {
    let mut flags = match kind {
        CellsKind::Full => {
            reach.sometimes("cells_full_frame", true);
            cells_flags::FULL
        }
        CellsKind::Delta => {
            reach.sometimes("cells_delta_frame", true);
            0
        }
        CellsKind::View => {
            reach.sometimes("cells_view_frame", true);
            cells_flags::FULL | cells_flags::VIEW
        }
    };

    if tape.bool() {
        flags |= cells_flags::SYNC_ACTIVE;
        reach.sometimes("cells_sync_active", true);
    }
    if tape.bool() {
        flags |= cells_flags::REVERSE_VIDEO;
    }
    if kind != CellsKind::View && tape.bool() {
        flags |= cells_flags::USES_SYNC;
    }

    let scroll = if kind == CellsKind::Delta && rows >= 3 && tape.bool() {
        let top = tape.uint_span(0, u64::from(rows - 3)) as u16;
        let bottom = tape.uint_span(u64::from(top + 2), u64::from(rows)) as u16;
        let max_mag = (bottom - top - 1).max(1) as i16;
        let mag = tape.uint_span(1, max_mag as u64) as i16;
        let delta = if tape.bool() { mag } else { -mag };
        flags |= cells_flags::HAS_SCROLL;
        reach.sometimes("cells_has_scroll", true);
        Some(ScrollShift { top, bottom, delta })
    } else {
        None
    };

    let colors = if tape.bool() {
        flags |= cells_flags::HAS_COLORS;
        reach.sometimes("cells_has_colors", true);
        let pal_count = tape.pick(4) as usize;
        let mut palette = Vec::with_capacity(pal_count);
        let mut next_idx: u16 = 0;
        for _ in 0..pal_count {
            next_idx += 1 + (tape.pick(16) as u16);
            if next_idx > 255 {
                break;
            }
            palette.push(PaletteOverride {
                idx: next_idx as u8,
                r: tape.pick(256) as u8,
                g: tape.pick(256) as u8,
                b: tape.pick(256) as u8,
            });
        }
        Some(ColorOverrides {
            fg: gen_color_spec(tape, false),
            bg: gen_color_spec(tape, false),
            cursor: gen_color_spec(tape, false),
            palette,
        })
    } else {
        None
    };

    let extra_styles = tape.pick(3) as usize;
    let mut styles = Vec::with_capacity(1 + extra_styles);
    styles.push(WireStyle::DEFAULT);
    for _ in 0..extra_styles {
        let ul = tape.pick(u64::from(cell_attrs::UNDERLINE_MAX + 1)) as u16;
        let base_attrs = (tape.pick(256) as u16) & 0x00ff;
        let attrs = base_attrs
            | (ul << cell_attrs::UNDERLINE_SHIFT)
            | if tape.bool() {
                cell_attrs::UNDERLINE_COLOR
            } else {
                0
            };
        styles.push(WireStyle {
            fg: gen_color_spec(tape, true),
            bg: gen_color_spec(tape, true),
            ul: gen_color_spec(tape, true),
            attrs,
        });
    }

    let mut dirty_rows = Vec::new();
    let mut clusters = Vec::new();
    for row_y in 0..rows {
        let include = tape.bool() || (row_y == 0 && dirty_rows.is_empty());
        if !include {
            continue;
        }
        let cell_count = tape.uint_span(1, u64::from(cols)) as usize;
        let mut cells = Vec::with_capacity(cell_count);
        let mut col = 0usize;
        for _ in 0..cell_count {
            if col >= cell_count {
                break;
            }
            let style_idx = tape.pick(styles.len() as u64) as u16;
            let cell_kind = tape.pick(5);
            if cell_kind == 0 {
                cells.push(WireCell {
                    content: 0,
                    style_idx,
                    width: 1,
                });
                col += 1;
            } else if cell_kind == 1 && col + 2 <= cell_count {
                let ch = SAMPLE_WIDE_CHARS[tape.pick(SAMPLE_WIDE_CHARS.len() as u64) as usize];
                cells.push(WireCell {
                    content: ch as u32,
                    style_idx,
                    width: 2,
                });
                cells.push(WireCell {
                    content: 0,
                    style_idx,
                    width: 0,
                });
                reach.sometimes("cells_wide_char", true);
                col += 2;
            } else if cell_kind == 2 {
                let cl = SAMPLE_CLUSTERS[tape.pick(SAMPLE_CLUSTERS.len() as u64) as usize];
                let idx = clusters.len() as u32;
                clusters.push(cl.to_owned());
                let is_wide = cl.starts_with('👍') && col + 2 <= cell_count;
                if is_wide {
                    cells.push(WireCell {
                        content: CELLS_CLUSTER_BASE + idx,
                        style_idx,
                        width: 2,
                    });
                    cells.push(WireCell {
                        content: 0,
                        style_idx,
                        width: 0,
                    });
                    col += 2;
                } else {
                    cells.push(WireCell {
                        content: CELLS_CLUSTER_BASE + idx,
                        style_idx,
                        width: 1,
                    });
                    col += 1;
                }
                reach.sometimes("cells_grapheme_cluster", true);
            } else {
                let ch = (b'!' + (tape.pick(90) as u8)) as u32;
                cells.push(WireCell {
                    content: ch,
                    style_idx,
                    width: 1,
                });
                col += 1;
            }
        }
        assert_eq!(
            col, cell_count,
            "gen_cells_frame failed to fill {cell_count} cells (stopped at {col})"
        );
        let rflags = if tape.bool() {
            row_flags::SOFT_WRAPPED
        } else {
            0
        };
        dirty_rows.push(WireRow {
            row_y,
            flags: rflags,
            cells,
        });
    }

    let hyperlinks = if !dirty_rows.is_empty() && tape.bool() {
        flags |= cells_flags::HAS_HYPERLINKS;
        reach.sometimes("cells_has_hyperlinks", true);
        let uris: Vec<String> = SAMPLE_URIS.iter().map(|s| (*s).to_owned()).collect();
        let mut spans = Vec::new();
        for row in &dirty_rows {
            if tape.bool() || spans.is_empty() {
                let start = tape.uint_span(0, u64::from(cols - 1)) as u16;
                let end = tape.uint_span(u64::from(start + 1), u64::from(cols)) as u16;
                let uri_idx = tape.pick(uris.len() as u64) as u16;
                spans.push(WireLinkSpan {
                    row: row.row_y,
                    start_col: start,
                    end_col: end,
                    uri_idx,
                });
            }
        }
        Some(WireHyperlinks { uris, spans })
    } else {
        None
    };

    let (cursor_col, cursor_row, cursor_flags) = if kind == CellsKind::View {
        (
            0,
            0,
            CellsHeader::pack_cursor_flags(false, false, false, WireCursorShape::Block, false),
        )
    } else {
        let shape = match tape.pick(4) {
            0 => WireCursorShape::Block,
            1 => WireCursorShape::Bar,
            2 => WireCursorShape::Underline,
            _ => WireCursorShape::BlockHollow,
        };
        (
            tape.pick(u64::from(cols)) as u16,
            tape.pick(u64::from(rows)) as u16,
            CellsHeader::pack_cursor_flags(
                tape.bool(),
                tape.bool(),
                tape.bool(),
                shape,
                tape.bool(),
            ),
        )
    };

    CellsFrame {
        header: CellsHeader {
            seq,
            frame_id,
            cols,
            rows,
            flags,
            cursor_col,
            cursor_row,
            cursor_flags,
            format_ver: CELLS_FORMAT_VER,
            dirty_row_count: dirty_rows.len() as u16,
        },
        scroll,
        colors,
        styles,
        rows: dirty_rows,
        clusters,
        hyperlinks,
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct CellsTranscript {
    live_sent: usize,
    view_sent: usize,
    total_decoded: usize,
    live_acked_applied: usize,
    stale_acks_discarded: usize,
    suspend_cycles: usize,
    lag_resyncs: usize,
    final_window_available: u16,
    d2c_bytes: Vec<u8>,
    c2d_bytes: Vec<u8>,
    final_clock_ns: u64,
}

fn check_cells_window_invariants(
    window: InflightWindow,
    suspended: bool,
    reach: &mut ReachTracker,
) {
    let bounds_ok = window.available() <= InflightWindow::CAPACITY
        && window.in_flight() <= InflightWindow::CAPACITY
        && window.available().checked_add(window.in_flight()) == Some(InflightWindow::CAPACITY)
        && window.can_send() == (window.available() > 0);
    reach.always("cells_window_bounds", bounds_ok);
    if suspended {
        reach.always(
            "cells_suspended_window_closed",
            window.available() == 0
                && window.in_flight() == InflightWindow::CAPACITY
                && !window.can_send(),
        );
    }
}

fn register_cells_reach_expectations(rt: &mut ReachTracker) {
    for name in [
        "cells_roundtrip_bit_identical",
        "cells_peek_flags_exact",
        "cells_window_bounds",
        "cells_suspended_window_closed",
        "cells_view_leaves_window_unchanged",
        "cells_frame_ack_conservation",
        "cells_window_liveness",
        "cells_frame_decode_ok",
        "cells_drain_clean",
    ] {
        rt.expect(ReachKind::Always, name);
    }
    for name in [
        "cells_full_frame",
        "cells_delta_frame",
        "cells_view_frame",
        "cells_sync_active",
        "cells_has_colors",
        "cells_has_hyperlinks",
        "cells_has_scroll",
        "cells_wide_char",
        "cells_grapheme_cluster",
        "cells_view_sent_while_window_full",
        "cells_batched_frame_ack",
        "cells_suspend_cycle",
        "cells_stale_ack_discarded_while_suspended",
        "cells_unsuspend_full_resync",
        "cells_lag_resync_reset",
        "cells_short_io_or_eagain",
        "cells_partition_then_heal",
        "cells_all_faults_combined",
    ] {
        rt.expect(ReachKind::Sometimes, name);
    }
}

fn run_cells_simnet_trial(
    tape: &mut Tape,
    reach: &mut ReachTracker,
    fault: WireFault,
    force_all_faults: bool,
) -> (bool, CellsTranscript) {
    let fault_mask = if force_all_faults {
        glyph_verify::reach::SwarmMask::all(4)
    } else if fault != WireFault::None {
        glyph_verify::reach::SwarmMask::from_bits(0b0011, 4)
    } else {
        swarm_fault_mask(tape, 4)
    };

    let faults = NetFaults {
        short_io: fault_mask.enabled(0),
        eagain_one_in: if fault_mask.enabled(1) { 3 } else { 0 },
        base_delay_ns: if fault_mask.enabled(2) { 1_000_000 } else { 0 },
        max_jitter_ns: if fault_mask.enabled(2) { 4_000_000 } else { 0 },
        ..NetFaults::none()
    };
    let partitions_enabled = fault_mask.enabled(3);
    if fault_mask.bits() == 0b1111 {
        reach.sometimes("cells_all_faults_combined", true);
    }

    let mut clock = SimClock::new();
    let mut net = SimNet::new();
    let pair = setup_local_pair(&mut net);
    net.set_faults(faults);

    let poller = SimPoll::new(&mut net);
    poller
        .register(&mut net, pair.daemon_fd, Interest::BOTH.edge())
        .expect("register daemon");
    poller
        .register(&mut net, pair.client_fd, Interest::BOTH.edge())
        .expect("register client");

    let stream_id: u32 = 1 + (tape.pick(16) as u32);
    let cols = tape.uint_span(6, 16) as u16;
    let rows = tape.uint_span(4, 9) as u16;
    // Always target >= CELLS_WINDOW + 3 live frames so the W=3 window must turn over.
    let target_live = (CELLS_WINDOW + 3) + (tape.pick(10) as usize);
    let target_views = 2 + (tape.pick(5) as usize);

    let mut daemon_tx: Vec<u8> = Vec::new();
    let mut daemon_tx_off: usize = 0;
    let mut daemon_decoder = FrameDecoder::default();
    let mut client_tx: Vec<u8> = Vec::new();
    let mut client_tx_off: usize = 0;
    let mut client_decoder = FrameDecoder::default();

    let mut d2c_bytes: Vec<u8> = Vec::new();
    let mut c2d_bytes: Vec<u8> = Vec::new();
    let mut expected_rx: VecDeque<(u32, CellsFrame)> = VecDeque::new();

    // Real production g3d-wire sliding window (`InflightWindow`, CAPACITY == 3).
    let mut window = InflightWindow::new();
    let mut suspended = false;
    let mut suspended_rounds: usize = 0;
    let mut saw_discard_this_suspend = false;
    let mut suspend_cycles: usize = 0;
    let mut lag_resyncs: usize = 0;
    let mut live_sent: usize = 0;
    let mut view_sent: usize = 0;
    let mut daemon_acks_applied: usize = 0;
    let mut daemon_acks_discarded_suspended: usize = 0;
    let mut total_decoded: usize = 0;
    let mut pending_acks: u16 = 0;
    let mut seq: u64 = 1;
    let mut live_frame_id: u64 = 0;
    let mut has_sent_live_full = false;
    let mut active_partition = false;
    let mut saw_partition_traffic = false;
    let mut decode_err = false;
    let mut dropped_a_byte = false;

    check_cells_window_invariants(window, suspended, reach);

    let mut recv_buf = [0u8; 512];

    let max_rounds = 128 + target_live * 8;
    for round in 0..max_rounds {
        // 1. Daemon lifecycle + queueing via real `termd_client::InflightWindow`:
        //    suspend/unsuspend (discarding stale pre-suspend acks), lag-resync `reset()`,
        //    uncounted `VIEW` replies, and paced live `FULL`/`DELTA` `CELLS` frames.
        if suspended {
            suspended_rounds += 1;
            check_cells_window_invariants(window, suspended, reach);
            let should_unsuspend = (saw_discard_this_suspend && tape.bool())
                || suspended_rounds >= 12
                || round >= max_rounds / 2;
            if should_unsuspend {
                suspended = false;
                suspended_rounds = 0;
                saw_discard_this_suspend = false;
                window.on_unsuspend();
                reach.always(
                    "cells_window_bounds",
                    window.available() == InflightWindow::CAPACITY
                        && window.in_flight() == 0
                        && window.can_send(),
                );
                // Match `g3d-termd` `apply_suspend(false)`: immediately emit a fresh `FULL`.
                live_frame_id = 1;
                has_sent_live_full = true;
                let frame =
                    gen_cells_frame(tape, CellsKind::Full, seq, live_frame_id, cols, rows, reach);
                seq += 1;
                let wire = encode_cells(stream_id, &frame).expect("encode unsuspend FULL CELLS");
                daemon_tx.extend_from_slice(&wire);
                expected_rx.push_back((stream_id, frame));
                window.on_send();
                live_sent += 1;
                reach.sometimes("cells_unsuspend_full_resync", true);
                check_cells_window_invariants(window, suspended, reach);
            }
        } else {
            let can_lifecycle_event =
                round < max_rounds / 2 && live_sent > 0 && live_sent < target_live;
            let enter_suspend = can_lifecycle_event
                && !active_partition
                && suspend_cycles < 2
                && (window.in_flight() > 0 || pending_acks > 0 || client_tx_off < client_tx.len())
                && tape.pick(8) == 0;
            let trigger_lag_resync = !enter_suspend
                && can_lifecycle_event
                && lag_resyncs < 2
                && window.in_flight() > 0
                && tape.pick(10) == 0;

            if enter_suspend {
                suspended = true;
                suspended_rounds = 0;
                saw_discard_this_suspend = false;
                suspend_cycles += 1;
                window.on_suspend();
                reach.sometimes("cells_suspend_cycle", true);
                check_cells_window_invariants(window, suspended, reach);
            } else if trigger_lag_resync {
                lag_resyncs += 1;
                window.reset();
                reach.always(
                    "cells_window_bounds",
                    window.available() == InflightWindow::CAPACITY
                        && window.in_flight() == 0
                        && window.can_send(),
                );
                // Match `g3d-termd` `resync_drained`: reset window ahead of a lag-resync `FULL`.
                live_frame_id = 1;
                has_sent_live_full = true;
                let frame =
                    gen_cells_frame(tape, CellsKind::Full, seq, live_frame_id, cols, rows, reach);
                seq += 1;
                let wire = encode_cells(stream_id, &frame).expect("encode lag-resync FULL CELLS");
                daemon_tx.extend_from_slice(&wire);
                expected_rx.push_back((stream_id, frame));
                window.on_send();
                live_sent += 1;
                reach.sometimes("cells_lag_resync_reset", true);
                check_cells_window_invariants(window, suspended, reach);
            } else {
                let want_view = view_sent < target_views
                    && (!window.can_send() || live_sent >= target_live || tape.pick(4) == 0);
                if want_view {
                    if !window.can_send() {
                        reach.sometimes("cells_view_sent_while_window_full", true);
                    }
                    let window_before = window;
                    let frame = gen_cells_frame(tape, CellsKind::View, seq, 1, cols, rows, reach);
                    seq += 1;
                    let wire = encode_cells(stream_id, &frame).expect("encode VIEW CELLS");
                    daemon_tx.extend_from_slice(&wire);
                    expected_rx.push_back((stream_id, frame));
                    view_sent += 1;
                    // Harness schedule: `VIEW` replies skip `window.on_send()` (mirroring
                    // `g3d-termd/src/owner.rs`, covered by `g3d-termd`'s integration suite) so
                    // `VIEW` frames exercise the real codec even when `!window.can_send()`.
                    reach.always(
                        "cells_view_leaves_window_unchanged",
                        window == window_before,
                    );
                    check_cells_window_invariants(window, suspended, reach);
                } else if live_sent < target_live && window.can_send() {
                    let kind = if !has_sent_live_full || tape.pick(5) == 0 {
                        live_frame_id = 1;
                        has_sent_live_full = true;
                        CellsKind::Full
                    } else {
                        live_frame_id += 1;
                        CellsKind::Delta
                    };
                    let frame = gen_cells_frame(tape, kind, seq, live_frame_id, cols, rows, reach);
                    seq += 1;
                    let wire = encode_cells(stream_id, &frame).expect("encode live CELLS");
                    daemon_tx.extend_from_slice(&wire);
                    expected_rx.push_back((stream_id, frame));
                    window.on_send();
                    live_sent += 1;
                    check_cells_window_invariants(window, suspended, reach);
                }
            }
        }

        // 2. Transient mid-stream partition toggle (never keep partitioned past the first half).
        if partitions_enabled && round < max_rounds / 2 && tape.pick(16) == 1 {
            if active_partition {
                net.heal_all();
                active_partition = false;
                if saw_partition_traffic {
                    reach.sometimes("cells_partition_then_heal", true);
                }
            } else {
                match tape.pick(3) {
                    0 => net.partition_local(&pair.daemon_name, &pair.client_name),
                    1 => net.partition_local(&pair.client_name, &pair.daemon_name),
                    _ => net.partition_local_both(&pair.daemon_name, &pair.client_name),
                }
                active_partition = true;
            }
        } else if active_partition && round >= max_rounds / 2 {
            net.heal_all();
            active_partition = false;
            if saw_partition_traffic {
                reach.sometimes("cells_partition_then_heal", true);
            }
        }

        // 3. Flush daemon -> client non-blockingly.
        if daemon_tx_off < daemon_tx.len() {
            let now = clock.now_ns();
            match simnet_send_io(
                &mut net,
                pair.daemon_fd,
                &daemon_tx[daemon_tx_off..],
                now,
                tape,
            ) {
                Ok(n) => {
                    let rem = daemon_tx.len() - daemon_tx_off;
                    if n < rem {
                        reach.sometimes("cells_short_io_or_eagain", true);
                    }
                    d2c_bytes.extend_from_slice(&daemon_tx[daemon_tx_off..daemon_tx_off + n]);
                    if fault == WireFault::DropByteUnderShortIo
                        && !dropped_a_byte
                        && n > 0
                        && n < rem
                    {
                        dropped_a_byte = true;
                        daemon_tx_off += n + 1;
                    } else {
                        daemon_tx_off += n;
                    }
                    if active_partition && net.in_flight_count() > 0 {
                        saw_partition_traffic = true;
                    }
                }
                Err(e) if e.kind() == io::ErrorKind::WouldBlock => {
                    reach.sometimes("cells_short_io_or_eagain", true);
                }
                Err(_) => {
                    decode_err = true;
                    reach.always("cells_frame_decode_ok", false);
                    break;
                }
            }
        }

        // 4. Advance virtual clock via SimPoll.
        let _ = poller.poll(&mut net, &mut clock, Some(8_000_000));

        // 5. Client reads & decodes CELLS frames via real FrameDecoder + decode_cells + peek_flags.
        let now = clock.now_ns();
        for _ in 0..8 {
            match simnet_recv_io(&mut net, pair.client_fd, &mut recv_buf, now, tape) {
                Ok(0) => break,
                Ok(n) => {
                    client_decoder.feed(&recv_buf[..n]);
                }
                Err(e) if e.kind() == io::ErrorKind::WouldBlock => {
                    if net.readable_bytes(pair.client_fd, now).unwrap_or(0) > 0 {
                        reach.sometimes("cells_short_io_or_eagain", true);
                    }
                    break;
                }
                Err(_) => {
                    decode_err = true;
                    reach.always("cells_frame_decode_ok", false);
                    break;
                }
            }
        }
        let mut client_decode_settled = false;
        for _ in 0..MAX_IO_STEPS {
            match client_decoder.next_frame() {
                Ok(Some(wire_frame)) => {
                    if wire_frame.ty != ty::CELLS || wire_frame.stream != stream_id {
                        decode_err = true;
                        reach.always("cells_frame_decode_ok", false);
                        client_decode_settled = true;
                        break;
                    }
                    let peeked = peek_flags(&wire_frame.payload);
                    let Ok(decoded) = decode_cells(&wire_frame.payload) else {
                        decode_err = true;
                        reach.always("cells_frame_decode_ok", false);
                        client_decode_settled = true;
                        break;
                    };
                    let peek_ok = peeked == Some(decoded.header.flags)
                        && cells_payload_is_view(&wire_frame.payload) == decoded.header.is_view()
                        && cells_payload_is_full(&wire_frame.payload) == decoded.header.is_full();
                    reach.always("cells_peek_flags_exact", peek_ok);

                    let expected = expected_rx.pop_front();
                    let exact =
                        expected.is_some_and(|(es, ef)| es == wire_frame.stream && ef == decoded);
                    reach.always("cells_roundtrip_bit_identical", exact);
                    total_decoded += 1;

                    // Harness client-side ack counter (real Stage client acking is verified in
                    // `verify_worker.rs` against `SessionWorker`).
                    if !decoded.header.is_view() {
                        pending_acks += 1;
                    }
                }
                Ok(None) => {
                    client_decode_settled = true;
                    break;
                }
                Err(_) => {
                    decode_err = true;
                    reach.always("cells_frame_decode_ok", false);
                    client_decode_settled = true;
                    break;
                }
            }
        }
        assert!(
            client_decode_settled,
            "run_cells_simnet_trial: client FrameDecoder loop exceeded {MAX_IO_STEPS} steps"
        );

        // 6. Client emits immediate or coalesced FRAME_ACK back to daemon.
        let flush_ack_now = pending_acks >= 2
            || (pending_acks > 0 && (live_sent >= target_live || round % 3 == 0 || tape.bool()));
        if flush_ack_now {
            if pending_acks >= 2 {
                reach.sometimes("cells_batched_frame_ack", true);
            }
            let ack_wire = encode_frame_ack(stream_id, pending_acks);
            client_tx.extend_from_slice(&ack_wire);
            pending_acks = 0;
        }
        if client_tx_off < client_tx.len() {
            let now = clock.now_ns();
            match simnet_send_io(
                &mut net,
                pair.client_fd,
                &client_tx[client_tx_off..],
                now,
                tape,
            ) {
                Ok(n) => {
                    c2d_bytes.extend_from_slice(&client_tx[client_tx_off..client_tx_off + n]);
                    client_tx_off += n;
                    if active_partition && net.in_flight_count() > 0 {
                        saw_partition_traffic = true;
                    }
                }
                Err(e) if e.kind() == io::ErrorKind::WouldBlock => {
                    reach.sometimes("cells_short_io_or_eagain", true);
                }
                Err(_) => {
                    decode_err = true;
                    reach.always("cells_frame_decode_ok", false);
                    break;
                }
            }
        }

        // 7. Daemon reads FRAME_ACK frames: discard stale pre-suspend acks while suspended;
        //    otherwise replenish real `InflightWindow` slots via `on_ack`.
        let now = clock.now_ns();
        for _ in 0..8 {
            match simnet_recv_io(&mut net, pair.daemon_fd, &mut recv_buf, now, tape) {
                Ok(0) => break,
                Ok(n) => daemon_decoder.feed(&recv_buf[..n]),
                Err(e) if e.kind() == io::ErrorKind::WouldBlock => break,
                Err(_) => {
                    decode_err = true;
                    reach.always("cells_frame_decode_ok", false);
                    break;
                }
            }
        }
        let mut daemon_decode_settled = false;
        for _ in 0..MAX_IO_STEPS {
            match daemon_decoder.next_frame() {
                Ok(Some(ack_frame)) => {
                    let parsed = (ack_frame.ty == ty::FRAME_ACK && ack_frame.stream == stream_id)
                        .then(|| parse_frame_ack(&ack_frame.payload))
                        .flatten();
                    let Some(count) = parsed else {
                        decode_err = true;
                        reach.always("cells_frame_decode_ok", false);
                        daemon_decode_settled = true;
                        break;
                    };
                    if suspended {
                        // Harness schedule mirroring `g3d-termd/src/owner.rs::drain_frame_acks`
                        // (real daemon filtering is covered by `g3d-termd`'s integration suite).
                        daemon_acks_discarded_suspended += usize::from(count);
                        saw_discard_this_suspend = true;
                        reach.sometimes("cells_stale_ack_discarded_while_suspended", true);
                    } else {
                        window.on_ack(u32::from(count));
                        daemon_acks_applied += usize::from(count);
                    }
                    check_cells_window_invariants(window, suspended, reach);
                }
                Ok(None) => {
                    daemon_decode_settled = true;
                    break;
                }
                Err(_) => {
                    decode_err = true;
                    reach.always("cells_frame_decode_ok", false);
                    daemon_decode_settled = true;
                    break;
                }
            }
        }
        assert!(
            daemon_decode_settled,
            "run_cells_simnet_trial: daemon FrameDecoder loop exceeded {MAX_IO_STEPS} steps"
        );

        if decode_err || reach.failed() {
            break;
        }

        // Once all target frames are queued & settled, finish cleanly.
        if !suspended
            && live_sent >= target_live
            && view_sent >= target_views
            && daemon_tx_off == daemon_tx.len()
            && client_tx_off == client_tx.len()
            && pending_acks == 0
            && net.in_flight_count() == 0
            && net
                .readable_bytes(pair.client_fd, clock.now_ns())
                .unwrap_or(1)
                == 0
            && net
                .readable_bytes(pair.daemon_fd, clock.now_ns())
                .unwrap_or(1)
                == 0
            && !active_partition
        {
            break;
        }
    }

    // Final unsuspend + heal + bidirectional quiescence drain.
    if suspended && !decode_err && !reach.failed() {
        suspended = false;
        window.on_unsuspend();
        live_frame_id = 1;
        has_sent_live_full = true;
        let frame = gen_cells_frame(tape, CellsKind::Full, seq, live_frame_id, cols, rows, reach);
        seq += 1;
        let wire = encode_cells(stream_id, &frame).expect("encode drain unsuspend FULL CELLS");
        daemon_tx.extend_from_slice(&wire);
        expected_rx.push_back((stream_id, frame));
        window.on_send();
        live_sent += 1;
        reach.sometimes("cells_unsuspend_full_resync", true);
        check_cells_window_invariants(window, suspended, reach);
    }
    if active_partition {
        net.heal_all();
        if saw_partition_traffic {
            reach.sometimes("cells_partition_then_heal", true);
        }
    }
    for _ in 0..4096 {
        if decode_err || reach.failed() {
            break;
        }
        if view_sent < target_views {
            let window_before = window;
            let frame = gen_cells_frame(tape, CellsKind::View, seq, 1, cols, rows, reach);
            seq += 1;
            let wire = encode_cells(stream_id, &frame).expect("encode drain VIEW CELLS");
            daemon_tx.extend_from_slice(&wire);
            expected_rx.push_back((stream_id, frame));
            view_sent += 1;
            reach.always(
                "cells_view_leaves_window_unchanged",
                window == window_before,
            );
            check_cells_window_invariants(window, suspended, reach);
        }
        if live_sent < target_live && window.can_send() {
            let kind = if !has_sent_live_full {
                live_frame_id = 1;
                has_sent_live_full = true;
                CellsKind::Full
            } else {
                live_frame_id += 1;
                CellsKind::Delta
            };
            let frame = gen_cells_frame(tape, kind, seq, live_frame_id, cols, rows, reach);
            seq += 1;
            let wire = encode_cells(stream_id, &frame).expect("encode drain CELLS");
            daemon_tx.extend_from_slice(&wire);
            expected_rx.push_back((stream_id, frame));
            window.on_send();
            live_sent += 1;
            check_cells_window_invariants(window, suspended, reach);
        }

        if daemon_tx_off < daemon_tx.len() {
            let now = clock.now_ns();
            if let Ok(n) = simnet_send_io(
                &mut net,
                pair.daemon_fd,
                &daemon_tx[daemon_tx_off..],
                now,
                tape,
            ) {
                d2c_bytes.extend_from_slice(&daemon_tx[daemon_tx_off..daemon_tx_off + n]);
                daemon_tx_off += n;
            }
        }
        if pending_acks > 0 {
            let ack_wire = encode_frame_ack(stream_id, pending_acks);
            client_tx.extend_from_slice(&ack_wire);
            pending_acks = 0;
        }
        if client_tx_off < client_tx.len() {
            let now = clock.now_ns();
            if let Ok(n) = simnet_send_io(
                &mut net,
                pair.client_fd,
                &client_tx[client_tx_off..],
                now,
                tape,
            ) {
                c2d_bytes.extend_from_slice(&client_tx[client_tx_off..client_tx_off + n]);
                client_tx_off += n;
            }
        }

        let _ = poller.poll(&mut net, &mut clock, Some(10_000_000));
        let now = clock.now_ns();

        let mut client_rx_settled = false;
        for _ in 0..MAX_IO_STEPS {
            match simnet_recv_io(&mut net, pair.client_fd, &mut recv_buf, now, tape) {
                Ok(0) => {
                    client_rx_settled = true;
                    break;
                }
                Ok(n) => client_decoder.feed(&recv_buf[..n]),
                Err(e) if e.kind() == io::ErrorKind::WouldBlock => {
                    client_rx_settled = true;
                    break;
                }
                Err(_) => {
                    decode_err = true;
                    client_rx_settled = true;
                    break;
                }
            }
        }
        assert!(
            client_rx_settled,
            "run_cells_simnet_trial: drain client recv exceeded {MAX_IO_STEPS} steps"
        );
        let mut client_dec_settled = false;
        for _ in 0..MAX_IO_STEPS {
            match client_decoder.next_frame() {
                Ok(Some(wf)) => {
                    if wf.ty != ty::CELLS || wf.stream != stream_id {
                        decode_err = true;
                        client_dec_settled = true;
                        break;
                    }
                    let peeked = peek_flags(&wf.payload);
                    let Ok(decoded) = decode_cells(&wf.payload) else {
                        decode_err = true;
                        client_dec_settled = true;
                        break;
                    };
                    reach.always(
                        "cells_peek_flags_exact",
                        peeked == Some(decoded.header.flags),
                    );
                    let exact = expected_rx
                        .pop_front()
                        .is_some_and(|(es, ef)| es == wf.stream && ef == decoded);
                    reach.always("cells_roundtrip_bit_identical", exact);
                    total_decoded += 1;
                    // Harness client-side ack counter (real Stage client acking is verified in
                    // `verify_worker.rs` against `SessionWorker`).
                    if !decoded.header.is_view() {
                        pending_acks += 1;
                    }
                }
                Ok(None) => {
                    client_dec_settled = true;
                    break;
                }
                Err(_) => {
                    decode_err = true;
                    client_dec_settled = true;
                    break;
                }
            }
        }
        assert!(
            client_dec_settled,
            "run_cells_simnet_trial: drain client FrameDecoder exceeded {MAX_IO_STEPS} steps"
        );

        let mut daemon_rx_settled = false;
        for _ in 0..MAX_IO_STEPS {
            match simnet_recv_io(&mut net, pair.daemon_fd, &mut recv_buf, now, tape) {
                Ok(0) => {
                    daemon_rx_settled = true;
                    break;
                }
                Ok(n) => daemon_decoder.feed(&recv_buf[..n]),
                Err(e) if e.kind() == io::ErrorKind::WouldBlock => {
                    daemon_rx_settled = true;
                    break;
                }
                Err(_) => {
                    decode_err = true;
                    daemon_rx_settled = true;
                    break;
                }
            }
        }
        assert!(
            daemon_rx_settled,
            "run_cells_simnet_trial: drain daemon recv exceeded {MAX_IO_STEPS} steps"
        );
        let mut daemon_dec_settled = false;
        for _ in 0..MAX_IO_STEPS {
            match daemon_decoder.next_frame() {
                Ok(Some(af)) => {
                    if let Some(cnt) = (af.ty == ty::FRAME_ACK && af.stream == stream_id)
                        .then(|| parse_frame_ack(&af.payload))
                        .flatten()
                    {
                        window.on_ack(u32::from(cnt));
                        daemon_acks_applied += usize::from(cnt);
                        check_cells_window_invariants(window, suspended, reach);
                    } else {
                        decode_err = true;
                        daemon_dec_settled = true;
                        break;
                    }
                }
                Ok(None) => {
                    daemon_dec_settled = true;
                    break;
                }
                Err(_) => {
                    decode_err = true;
                    daemon_dec_settled = true;
                    break;
                }
            }
        }
        assert!(
            daemon_dec_settled,
            "run_cells_simnet_trial: drain daemon FrameDecoder exceeded {MAX_IO_STEPS} steps"
        );

        if daemon_tx_off == daemon_tx.len()
            && client_tx_off == client_tx.len()
            && pending_acks == 0
            && net.in_flight_count() == 0
            && net
                .readable_bytes(pair.client_fd, clock.now_ns())
                .unwrap_or(1)
                == 0
            && net
                .readable_bytes(pair.daemon_fd, clock.now_ns())
                .unwrap_or(1)
                == 0
            && view_sent >= target_views
            && (live_sent >= target_live || !window.can_send())
        {
            break;
        }
    }

    reach.always(
        "cells_frame_decode_ok",
        !decode_err && client_decoder.pending() == 0 && daemon_decoder.pending() == 0,
    );
    reach.always(
        "cells_window_liveness",
        live_sent >= target_live && view_sent >= target_views,
    );
    reach.always(
        "cells_frame_ack_conservation",
        daemon_acks_applied + daemon_acks_discarded_suspended == live_sent
            && window == InflightWindow::new(),
    );
    check_cells_window_invariants(window, suspended, reach);
    let clean = expected_rx.is_empty()
        && client_decoder.pending() == 0
        && daemon_decoder.pending() == 0
        && total_decoded == live_sent + view_sent
        && net.in_flight_count() == 0
        && net
            .readable_bytes(pair.client_fd, clock.now_ns())
            .unwrap_or(1)
            == 0
        && net
            .readable_bytes(pair.daemon_fd, clock.now_ns())
            .unwrap_or(1)
            == 0;
    reach.always("cells_drain_clean", clean);

    let transcript = CellsTranscript {
        live_sent,
        view_sent,
        total_decoded,
        live_acked_applied: daemon_acks_applied,
        stale_acks_discarded: daemon_acks_discarded_suspended,
        suspend_cycles,
        lag_resyncs,
        final_window_available: window.available(),
        d2c_bytes,
        c2d_bytes,
        final_clock_ns: clock.now_ns(),
    };
    (!reach.failed(), transcript)
}

// ── Test 1: real rmux-dp/1 DataFrameOutbox + DataFrameReader over faulty SimNet ───────────────

/// Promise: [`DataFrameOutbox`] preserves every started in-flight frame across short writes,
/// `WouldBlock`, latency/jitter, and partitions; keeps `StreamReset` strictly ahead of later
/// stream data; preserves lane isolation between datagrams, stream frames, and outbound resets;
/// and delivers the exact un-evicted frame sequence to [`DataFrameReader`] once healed.
///
/// Method: ShortLex + Groce swarm-masked `Tape` PBT with `ReachTracker` driving real
/// `agent_dp_wire::{DataFrameOutbox, DataFrameReader}` over `SimNet` + edge-triggered `SimPoll`.
#[test]
fn data_frame_outbox_preserves_in_flight_frames_and_lane_isolation_over_faulty_simnet() {
    let mut campaign_reach = ReachTracker::new();
    register_dp_reach_expectations(&mut campaign_reach);

    let opts = TrialOptions {
        name: "dp_outbox_i10_simnet".to_owned(),
        seed: 0xD10B_5147,
        trials: 96,
        shrink_replays: 256,
        ..TrialOptions::default()
    };

    let proof = check(&opts, |tape| {
        let mut trial_reach = ReachTracker::new();
        let ok = run_dp_simnet_trial(tape, &mut trial_reach, WireFault::None);
        if !tape.is_rejected() {
            campaign_reach.merge(&trial_reach);
        }
        ok && !trial_reach.failed()
    });
    proof.assert_ok();
    campaign_reach.assert_all();
}

// ── Test 2: real g3d-wire CELLS + FRAME_ACK codecs & InflightWindow over SimNet + bt1_ replay ─

/// Promise: real `g3d-wire` `CELLS` (`FULL`, `DELTA`, `VIEW`) and `FRAME_ACK` codecs roundtrip
/// bit-identically through [`FrameDecoder`] and `peek_flags` over faulty `SimNet` while real
/// [`InflightWindow`] maintains its `W = 3` slot bounds across sends, batched acks,
/// `on_suspend`/`on_unsuspend`, and `reset()`, reproducing bit-exact wire transcripts from a
/// recorded `bt1_` token.
///
/// Scope note: [`InflightWindow`] owns the sliding-window arithmetic, saturation,
/// suspend/unsuspend, and reset state machine; `VIEW` non-consumption and pre-suspend ack
/// filtering are harness-scheduled here to exercise the wire codecs under realistic traffic
/// (their production implementations live in `g3d-termd/src/owner.rs` — covered by `g3d-termd`'s
/// integration suite — and `SessionWorker` — covered by `verify_worker.rs`).
///
/// Method: ShortLex + Groce swarm-masked `Tape` PBT with `ReachTracker` driving real
/// `termd_client::{frame, cells, InflightWindow}` over `SimNet` + `SimPoll`, plus strict `bt1_`
/// record/replay verification.
#[test]
fn g3d_wire_cells_and_frame_ack_roundtrip_bit_exact_with_inflight_window_over_simnet() {
    let mut campaign_reach = ReachTracker::new();
    register_cells_reach_expectations(&mut campaign_reach);

    let opts = TrialOptions {
        name: "g3d_wire_cells_simnet".to_owned(),
        seed: 0xC311_5A04,
        trials: 64,
        shrink_replays: 256,
        ..TrialOptions::default()
    };

    let proof = check(&opts, |tape| {
        let mut trial_reach = ReachTracker::new();
        let (ok, _) = run_cells_simnet_trial(tape, &mut trial_reach, WireFault::None, false);
        if !tape.is_rejected() {
            campaign_reach.merge(&trial_reach);
        }
        ok && !trial_reach.failed()
    });
    proof.assert_ok();
    campaign_reach.assert_all();

    // Bit-exact bt1_ token recording and strict replay reproduction.
    let mut record_tape = Tape::fresh_biased(0x5147_BEEF);
    let mut record_reach = ReachTracker::new();
    let (ok_orig, orig_transcript) =
        run_cells_simnet_trial(&mut record_tape, &mut record_reach, WireFault::None, true);
    assert!(ok_orig, "recorded all-faults CELLS trial must succeed");
    assert_eq!(
        InflightWindow::CAPACITY,
        3,
        "protocol 1.15/1.16 CELLS sliding window capacity is 3"
    );
    assert_eq!(
        orig_transcript.final_window_available,
        InflightWindow::CAPACITY,
        "quiesced InflightWindow must return to full capacity"
    );
    assert!(
        orig_transcript.total_decoded >= CELLS_WINDOW + 5,
        "expected non-trivial decoded CELLS count, got {}",
        orig_transcript.total_decoded
    );
    assert!(!orig_transcript.d2c_bytes.is_empty());
    assert!(!orig_transcript.c2d_bytes.is_empty());
    assert!(
        orig_transcript.final_clock_ns > 0,
        "all-faults CELLS trial must advance virtual clock under base_delay_ns + max_jitter_ns"
    );

    let token = encode_token("g3d_wire_cells_simnet", record_tape.draws());
    assert!(token.starts_with("bt1_"));
    let decoded_tok = decode_token(&token).expect("decode bt1_ token");
    assert_eq!(decoded_tok.suite, "g3d_wire_cells_simnet");

    let mut replay_tape = Tape::replaying_strict(decoded_tok.draws);
    let mut replay_reach = ReachTracker::new();
    let (ok_replay, replay_transcript) =
        run_cells_simnet_trial(&mut replay_tape, &mut replay_reach, WireFault::None, true);
    assert!(ok_replay, "strict bt1_ replay must succeed");
    assert_eq!(
        replay_tape.check_exact(),
        None,
        "strict bt1_ replay must consume exact recorded draws with zero drift"
    );
    assert_eq!(
        replay_transcript, orig_transcript,
        "bt1_ replay must reproduce bit-identical wire transcripts, clock, and frame counts"
    );
}

// ── Test 3a: real DataFrameOutbox/DataFrameReader half-close, truncation, and peer reset ──────

/// Promise: [`DataFrameOutbox`] and [`DataFrameReader`] deliver all buffered frames (including
/// empty payloads) before clean `Eof` on half-close, fail subsequent writes with `BrokenPipe`,
/// report `UnexpectedEof` on truncated headers or payloads, and propagate `ConnectionReset` on
/// peer reset.
///
/// Method: Deterministic `SimNet` + `SimPoll` transport lifecycle fault matrix with bounded I/O
/// loops.
#[test]
fn data_frame_stream_handles_half_close_truncation_and_reset_cleanly() {
    // 1. Clean half-close: buffered DataFrames (including empty payloads) arrive intact, then Eof;
    //    subsequent writes to the half-closed writer return BrokenPipe.
    {
        let mut tape = Tape::fresh(0x1111);
        let mut clock = SimClock::new();
        let mut net = SimNet::new();
        let pair = setup_ipv4_pair(&mut net, &clock, &mut tape);
        net.set_faults(NetFaults {
            short_io: true,
            base_delay_ns: 2_000_000,
            ..NetFaults::none()
        });
        let poller = SimPoll::new(&mut net);
        poller
            .register(&mut net, pair.reader_fd, Interest::READABLE.edge())
            .expect("register reader");

        let frames = [
            DataFrame::Datagram(Vec::new()),
            DataFrame::StreamNew(b"gop-head".to_vec()),
            DataFrame::StreamAppend(b"au-chunk".to_vec()),
            DataFrame::StreamReset {
                direction: ResetDirection::Outbound,
                error_code: 9,
            },
            DataFrame::PathTelemetry(PathTelemetry {
                srtt_us: 1500,
                cwnd_bytes: 65_536,
                lost_packets: 1,
                max_datagram_payload: 1200,
                tx_queue_age_ms: 55,
                flags: TELEMETRY_FLAG_STALLED_50MS | TELEMETRY_FLAG_CONGESTED,
                pacing_rate_kbps: 12_000,
            }),
        ];

        let mut outbox = DataFrameOutbox::new();
        for f in &frames {
            outbox.push(f).expect("push");
            for _ in 0..MAX_IO_STEPS {
                if !outbox.has_pending() {
                    break;
                }
                let now = clock.now_ns();
                outbox
                    .flush_with(|b| simnet_send_io(&mut net, pair.writer_fd, b, now, &mut tape))
                    .expect("flush");
            }
            assert!(
                !outbox.has_pending(),
                "outbox failed to flush {f:?} within {MAX_IO_STEPS} steps"
            );
        }
        net.shutdown_write(pair.writer_fd, clock.now_ns(), &mut tape)
            .expect("shutdown_write");

        // Writing after shutdown_write fails with BrokenPipe.
        outbox
            .push(&DataFrame::Datagram(b"after-close".to_vec()))
            .expect("push after half-close");
        let pipe_err = outbox
            .flush_with(|b| simnet_send_io(&mut net, pair.writer_fd, b, clock.now_ns(), &mut tape))
            .expect_err("write after shutdown_write must fail");
        assert_eq!(pipe_err.kind(), io::ErrorKind::BrokenPipe);

        let mut reader = DataFrameReader::new();
        let mut got = Vec::new();
        let mut saw_eof = false;
        for _ in 0..256 {
            let _ = poller.poll(&mut net, &mut clock, Some(5_000_000));
            let now = clock.now_ns();
            match reader
                .try_read_with(|dst| simnet_recv_io(&mut net, pair.reader_fd, dst, now, &mut tape))
                .expect("clean read")
            {
                DataFrameReadStep::Frame(f) => got.push(f),
                DataFrameReadStep::WouldBlock => continue,
                DataFrameReadStep::Eof => {
                    saw_eof = true;
                    break;
                }
            }
        }
        assert!(saw_eof, "expected clean Eof after shutdown_write");
        assert_eq!(got, frames);
        // Repeated read after Eof stays clean Eof.
        assert_eq!(
            reader
                .try_read_with(|dst| {
                    simnet_recv_io(&mut net, pair.reader_fd, dst, clock.now_ns(), &mut tape)
                })
                .expect("repeated eof"),
            DataFrameReadStep::Eof
        );
    }

    // 2. Truncated mid-header AND mid-payload EOF both yield UnexpectedEof cleanly without panic.
    for (label, raw) in [
        ("mid_header", vec![OP_STREAM_NEW, 10, 0]),
        ("mid_payload", vec![OP_DATAGRAM, 12, 0, 0, 0, 1, 2, 3, 4, 5]),
    ] {
        let mut tape = Tape::fresh(0x2222);
        let clock = SimClock::new();
        let mut net = SimNet::new();
        let pair = setup_ipv4_pair(&mut net, &clock, &mut tape);
        net.send(pair.writer_fd, &raw, clock.now_ns(), &mut tape)
            .expect("send truncated bytes");
        net.shutdown_write(pair.writer_fd, clock.now_ns(), &mut tape)
            .expect("shutdown_write");
        let mut reader = DataFrameReader::new();
        let err = reader
            .try_read_with(|dst| {
                simnet_recv_io(&mut net, pair.reader_fd, dst, clock.now_ns(), &mut tape)
            })
            .expect_err("truncated frame must fail with UnexpectedEof");
        assert_eq!(
            err.kind(),
            io::ErrorKind::UnexpectedEof,
            "{label}: expected UnexpectedEof, got {err:?}"
        );
    }

    // 3. SimNet reset_socket propagates ConnectionReset to both writer outbox and reader, and
    //    SimPoll signals error + hangup.
    {
        let mut tape = Tape::fresh(0x3333);
        let mut clock = SimClock::new();
        let mut net = SimNet::new();
        let pair = setup_ipv4_pair(&mut net, &clock, &mut tape);
        let poller = SimPoll::new(&mut net);
        poller
            .register(&mut net, pair.reader_fd, Interest::READABLE)
            .expect("register reader");

        net.reset_socket(pair.writer_fd).expect("reset_socket");
        let events = poller
            .poll(&mut net, &mut clock, Some(0))
            .expect("poll after reset");
        assert!(
            events
                .iter()
                .any(|e| e.fd == pair.reader_fd && e.ready.error && e.ready.hangup),
            "expected error+hangup readiness on reset peer, got {events:?}"
        );

        let mut outbox = DataFrameOutbox::new();
        outbox
            .push(&DataFrame::StreamNew(b"post-reset".to_vec()))
            .expect("push");
        let werr = outbox
            .flush_with(|b| simnet_send_io(&mut net, pair.writer_fd, b, clock.now_ns(), &mut tape))
            .expect_err("flush on reset socket must fail");
        assert_eq!(werr.kind(), io::ErrorKind::ConnectionReset);

        let mut reader = DataFrameReader::new();
        let rerr = reader
            .try_read_with(|dst| {
                simnet_recv_io(&mut net, pair.reader_fd, dst, clock.now_ns(), &mut tape)
            })
            .expect_err("read on reset peer must fail");
        assert_eq!(rerr.kind(), io::ErrorKind::ConnectionReset);

        // Also verify NetFaults { reset_one_in: 1 } yields SimIoKind::ConnectionReset.
        let mut net2 = SimNet::new();
        let (a, _b) = net2.socketpair(true);
        net2.set_faults(NetFaults {
            reset_one_in: 1,
            ..NetFaults::none()
        });
        let sim_err = net2
            .send(a, b"hi", 0, &mut tape)
            .expect_err("reset_one_in=1 must fail");
        assert_eq!(sim_err.kind, SimIoKind::ConnectionReset);
    }
}

// ── Test 3b: real DataFrameReader/DataFrameOutbox DataFrameError negative taxonomy ──────────────

/// Promise: [`DataFrameReader`] (under `short_io` over `SimNet`) and [`DataFrameOutbox::push`]
/// classify every malformed header or oversized payload into its exact [`DataFrameError`]
/// variant.
///
/// Method: Deterministic malformed-wire matrix driving real `agent_dp_wire::{DataFrameReader,
/// DataFrameOutbox}` over `SimNet` with `short_io: true`.
#[test]
fn data_frame_reader_and_outbox_reject_malformed_headers_and_oversized_payloads() {
    // 1. DataFrameError taxonomy over SimNet (including short_io):
    //    UnknownOp, InvalidResetDirection, BadResetLen, BadTelemetryLen, PayloadTooLarge.
    let bad_cases: Vec<(&str, Vec<u8>, DataFrameError)> = vec![
        (
            "UnknownOp",
            vec![0x7F, 0, 0, 0, 0],
            DataFrameError::UnknownOp(0x7F),
        ),
        (
            "InvalidResetDirection",
            {
                let mut v = vec![OP_STREAM_RESET, 8, 0, 0, 0];
                v.extend_from_slice(&42u32.to_le_bytes());
                v.extend_from_slice(&7u32.to_le_bytes());
                v
            },
            DataFrameError::InvalidResetDirection(42),
        ),
        (
            "BadResetLen",
            vec![OP_STREAM_RESET, 4, 0, 0, 0, 0, 0, 0, 0],
            DataFrameError::BadResetLen(4),
        ),
        (
            "BadTelemetryLen",
            {
                let mut v = vec![OP_PATH_TELEMETRY, 12, 0, 0, 0];
                v.extend_from_slice(&[0u8; 12]);
                v
            },
            DataFrameError::BadTelemetryLen(12),
        ),
        (
            "PayloadTooLarge",
            {
                let mut v = vec![OP_DATAGRAM];
                v.extend_from_slice(&((MAX_DATA_FRAME_PAYLOAD as u32) + 1).to_le_bytes());
                v
            },
            DataFrameError::PayloadTooLarge(MAX_DATA_FRAME_PAYLOAD + 1),
        ),
    ];

    for (label, raw, expected_err) in bad_cases {
        let mut tape = Tape::fresh(0x4444);
        let mut clock = SimClock::new();
        let mut net = SimNet::new();
        let pair = setup_ipv4_pair(&mut net, &clock, &mut tape);
        net.set_faults(NetFaults {
            short_io: true,
            ..NetFaults::none()
        });
        let mut off = 0usize;
        for _ in 0..MAX_IO_STEPS {
            if off >= raw.len() {
                break;
            }
            let n = simnet_send_io(
                &mut net,
                pair.writer_fd,
                &raw[off..],
                clock.now_ns(),
                &mut tape,
            )
            .expect("send malformed frame bytes");
            assert!(n > 0, "{label}: send returned 0 bytes at offset {off}");
            off += n;
        }
        assert_eq!(
            off,
            raw.len(),
            "{label}: failed to send {} malformed bytes within {MAX_IO_STEPS} steps",
            raw.len()
        );

        let mut reader = DataFrameReader::new();
        let mut got_err = None;
        for _ in 0..MAX_IO_STEPS {
            match reader.try_read_with(|dst| {
                simnet_recv_io(&mut net, pair.reader_fd, dst, clock.now_ns(), &mut tape)
            }) {
                Ok(DataFrameReadStep::WouldBlock) => {
                    clock.advance_ms(1);
                    net.deliver_due(clock.now_ns());
                }
                Ok(other) => panic!("{label}: expected error, got {other:?}"),
                Err(e) => {
                    got_err = Some(e);
                    break;
                }
            }
        }
        let err = got_err.unwrap_or_else(|| {
            panic!(
                "{label}: malformed frame did not produce DataFrameError within {MAX_IO_STEPS} read steps"
            )
        });
        assert_eq!(err.kind(), io::ErrorKind::InvalidData, "{label}");
        let inner = err
            .get_ref()
            .and_then(|e| e.downcast_ref::<DataFrameError>())
            .unwrap_or_else(|| panic!("{label}: expected inner DataFrameError, got {err:?}"));
        assert_eq!(inner, &expected_err, "{label}");
    }

    // 5. DataFrameOutbox::push also rejects oversized payload directly before encoding.
    let mut outbox = DataFrameOutbox::new();
    let oversized = DataFrame::StreamAppend(vec![0u8; MAX_DATA_FRAME_PAYLOAD + 1]);
    assert_eq!(
        outbox.push(&oversized),
        Err(DataFrameError::PayloadTooLarge(MAX_DATA_FRAME_PAYLOAD + 1))
    );
}

// ── Test 4a: real g3d-wire negative taxonomy (FrameDecoder, parse_frame_ack, decode_cells) ────

/// Promise: real `g3d-wire` codecs reject every invalid `FRAME_ACK`, bad frame header length,
/// oversized frame, and malformed or truncated `CELLS` payload with its exact error variant
/// (`FrameError` / `CellsError` / `None`).
///
/// Method: Deterministic negative & boundary taxonomy assertions against real `parse_frame_ack`,
/// [`FrameDecoder`], `peek_flags`, and `decode_cells`.
#[test]
fn g3d_wire_rejects_malformed_frame_headers_frame_acks_and_cells_payloads() {
    // 1. Real termd_client::frame::parse_frame_ack negative & boundary taxonomy:
    //    accepts only exact 2-byte little-endian non-zero u16 counts (1..=u16::MAX).
    assert_eq!(parse_frame_ack(&0u16.to_le_bytes()), None);
    assert_eq!(parse_frame_ack(&[]), None);
    assert_eq!(parse_frame_ack(&[1]), None);
    assert_eq!(parse_frame_ack(&[1, 0, 0]), None);
    assert_eq!(parse_frame_ack(&0u32.to_le_bytes()), None);
    assert_eq!(parse_frame_ack(&1u32.to_le_bytes()), None);
    assert_eq!(parse_frame_ack(&[1, 0, 0, 0, 0]), None);

    for (idx, count) in [
        1u16,
        2,
        CELLS_INFLIGHT_WINDOW,
        255,
        256,
        1024,
        u16::MAX - 1,
        u16::MAX,
    ]
    .into_iter()
    .enumerate()
    {
        assert_eq!(parse_frame_ack(&count.to_le_bytes()), Some(count));
        let stream = 100 + idx as u32;
        let wire = encode_frame_ack(stream, count);
        let mut dec = FrameDecoder::default();
        dec.feed(&wire);
        let wf = dec
            .next_frame()
            .expect("valid FRAME_ACK wire frame")
            .expect("complete FRAME_ACK wire frame");
        assert_eq!(wf.ty, ty::FRAME_ACK);
        assert_eq!(wf.stream, stream);
        assert_eq!(parse_frame_ack(&wf.payload), Some(count));
        assert_eq!(dec.pending(), 0);
    }

    // Real FrameDecoder framing error taxonomy: BadLen (< 8) and TooLarge (> max_frame).
    for bad_len in [0u32, 1, 7] {
        let mut dec = FrameDecoder::default();
        dec.feed(&bad_len.to_le_bytes());
        assert_eq!(dec.next_frame(), Err(FrameError::BadLen(bad_len)));
    }
    {
        let mut dec = FrameDecoder::new(64);
        let oversize = encode(ty::OUTPUT, 7, &[0xAB; 65]);
        dec.feed(&oversize);
        assert_eq!(
            dec.next_frame(),
            Err(FrameError::TooLarge { len: 65, max: 64 })
        );
    }

    // 2. Real termd_client::cells::decode_cells negative taxonomy on mutated wire bytes:
    //    ScrollShift::reserved != 0, invalid format_ver, unknown flags bits, VIEW without FULL,
    //    HAS_SCROLL with FULL, cursor_flags reserved bit, truncated headers/bodies, trailing byte.
    let valid_scroll_delta = CellsFrame {
        header: CellsHeader {
            seq: 42,
            frame_id: 2,
            cols: 12,
            rows: 6,
            flags: cells_flags::HAS_SCROLL | cells_flags::HAS_COLORS | cells_flags::HAS_HYPERLINKS,
            cursor_col: 3,
            cursor_row: 4,
            cursor_flags: CellsHeader::pack_cursor_flags(
                true,
                false,
                false,
                WireCursorShape::Bar,
                false,
            ),
            format_ver: CELLS_FORMAT_VER,
            dirty_row_count: 1,
        },
        scroll: Some(ScrollShift {
            top: 0,
            bottom: 6,
            delta: -1,
        }),
        colors: Some(ColorOverrides {
            fg: ColorSpec::Rgb(0xee, 0xee, 0xee),
            bg: ColorSpec::Default,
            cursor: ColorSpec::Rgb(0x10, 0x20, 0x30),
            palette: vec![PaletteOverride {
                idx: 1,
                r: 255,
                g: 0,
                b: 0,
            }],
        }),
        styles: vec![WireStyle::DEFAULT],
        rows: vec![WireRow {
            row_y: 5,
            flags: row_flags::SOFT_WRAPPED,
            cells: vec![
                WireCell {
                    content: u32::from(b'X'),
                    style_idx: 0,
                    width: 1,
                },
                WireCell {
                    content: CELLS_CLUSTER_BASE,
                    style_idx: 0,
                    width: 1,
                },
            ],
        }],
        clusters: vec!["e\u{0301}".to_owned()],
        hyperlinks: Some(WireHyperlinks {
            uris: vec!["https://example.invalid/doc".to_owned()],
            spans: vec![WireLinkSpan {
                row: 5,
                start_col: 0,
                end_col: 2,
                uri_idx: 0,
            }],
        }),
    };
    let delta_payload = encode_cells_payload(&valid_scroll_delta).expect("encode scroll delta");
    assert_eq!(decode_cells(&delta_payload), Ok(valid_scroll_delta));

    // ScrollShift::reserved sits at bytes [38..40] (after 32-byte header + top/bottom/delta).
    let scroll_reserved_off = CELLS_HEADER_LEN + 6;
    assert_eq!(
        &delta_payload[scroll_reserved_off..scroll_reserved_off + 2],
        &[0, 0]
    );
    for bad_reserved in [1u16, 0x0100, u16::MAX] {
        let mut bad = delta_payload.clone();
        bad[scroll_reserved_off..scroll_reserved_off + 2]
            .copy_from_slice(&bad_reserved.to_le_bytes());
        assert_eq!(
            decode_cells(&bad),
            Err(CellsError::NonZeroReserved("ScrollShift::reserved")),
            "ScrollShift::reserved={bad_reserved:#06x} must be rejected"
        );
    }

    // Invalid format_ver (header offset 29).
    for bad_ver in [0u8, CELLS_FORMAT_VER + 1, u8::MAX] {
        let mut bad = delta_payload.clone();
        bad[29] = bad_ver;
        assert_eq!(
            decode_cells(&bad),
            Err(CellsError::UnsupportedFormatVer(bad_ver))
        );
    }

    // Unknown flags bits above cells_flags::KNOWN_MASK.
    for bad_bit in [1u32 << 8, 1u32 << 15, 1u32 << 31] {
        let mut bad = delta_payload.clone();
        let flags = cells_flags::HAS_SCROLL | bad_bit;
        bad[CELLS_FLAGS_OFFSET..CELLS_FLAGS_OFFSET + 4].copy_from_slice(&flags.to_le_bytes());
        assert_eq!(decode_cells(&bad), Err(CellsError::UnknownFlags(flags)));
    }

    // VIEW without FULL.
    {
        let mut bad = delta_payload.clone();
        bad[CELLS_FLAGS_OFFSET..CELLS_FLAGS_OFFSET + 4]
            .copy_from_slice(&cells_flags::VIEW.to_le_bytes());
        assert_eq!(
            decode_cells(&bad),
            Err(CellsError::InvalidFlagCombination("VIEW requires FULL"))
        );
    }

    // HAS_SCROLL paired with FULL.
    {
        let mut bad = delta_payload.clone();
        let flags = cells_flags::FULL | cells_flags::HAS_SCROLL;
        bad[CELLS_FLAGS_OFFSET..CELLS_FLAGS_OFFSET + 4].copy_from_slice(&flags.to_le_bytes());
        assert_eq!(
            decode_cells(&bad),
            Err(CellsError::InvalidFlagCombination(
                "HAS_SCROLL cannot be set with FULL"
            ))
        );
    }

    // Non-zero cursor_flags reserved bit 7 (header offset 28).
    {
        let mut bad = delta_payload.clone();
        bad[28] |= 0x80;
        assert_eq!(
            decode_cells(&bad),
            Err(CellsError::NonZeroReserved("cursor_flags bit 7"))
        );
    }

    // Every strict prefix (truncated header 0..32 AND truncated body 32..len) returns Truncated.
    for len in 0..delta_payload.len() {
        assert!(
            matches!(
                decode_cells(&delta_payload[..len]),
                Err(CellsError::Truncated { .. })
            ),
            "prefix len={len} of {} B CELLS payload must return Truncated",
            delta_payload.len()
        );
        if len < CELLS_FLAGS_OFFSET + 4 {
            assert_eq!(peek_flags(&delta_payload[..len]), None);
        } else {
            assert!(peek_flags(&delta_payload[..len]).is_some());
        }
    }

    // Trailing bytes after a complete CELLS payload are rejected.
    {
        let mut bad = delta_payload.clone();
        bad.push(0);
        assert_eq!(decode_cells(&bad), Err(CellsError::TrailingBytes(1)));
    }
}

// ── Test 4b: real FrameDecoder >64 KiB compaction over short_io SimNet ────────────────────────

/// Promise: real [`FrameDecoder`] compacts past its 64 KiB buffer threshold repeatedly without
/// corrupting `CELLS`, `OUTPUT`, or `FRAME_ACK` frames whose unread bytes straddle compaction
/// boundaries under `short_io`.
///
/// Method: Deterministic >220 KiB `short_io` `SimNet` stream driving real `FrameDecoder`,
/// `decode_cells`, `parse_output`, and `parse_frame_ack` across at least 3 live `>64 KiB`
/// compactions.
#[test]
fn frame_decoder_compacts_past_64kib_without_corrupting_straddling_frames() {
    // Pump >220 KiB of real CELLS / OUTPUT / FRAME_ACK frames in small chunks while keeping
    // unread bytes straddling FrameDecoder::feed's compaction threshold
    // (`start > 64 * 1024 && start * 2 > buf.len()`) multiple times, asserting every frame's
    // type, stream ID, raw payload, and semantic decode match bit-for-bit.
    enum ExpectedWire {
        Cells {
            stream: u32,
            frame: CellsFrame,
            payload: Vec<u8>,
        },
        Output {
            stream: u32,
            seq: u64,
            data: Vec<u8>,
            payload: Vec<u8>,
        },
        FrameAck {
            stream: u32,
            count: u16,
            payload: Vec<u8>,
        },
    }

    let mut tape = Tape::fresh(0xC049_AC71);
    let mut dummy_reach = ReachTracker::new();
    let mut wire_stream: Vec<u8> = Vec::with_capacity(256 * 1024);
    let mut expected: VecDeque<ExpectedWire> = VecDeque::new();
    let mut max_frame_wire_len: usize = 0;

    for idx in 0u64..1024 {
        if wire_stream.len() >= 230 * 1024 {
            break;
        }
        let stream = 1 + ((idx as u32) % 37);
        let wire = match idx % 3 {
            0 => {
                let kind = match (idx / 3) % 3 {
                    0 => CellsKind::Full,
                    1 => CellsKind::Delta,
                    _ => CellsKind::View,
                };
                let frame_id = if kind == CellsKind::Delta {
                    2 + (idx % 16)
                } else {
                    1
                };
                let frame =
                    gen_cells_frame(&mut tape, kind, idx + 1, frame_id, 14, 8, &mut dummy_reach);
                let wire = encode_cells(stream, &frame).expect("encode CELLS for compaction");
                let payload = wire[HEADER_LEN..].to_vec();
                expected.push_back(ExpectedWire::Cells {
                    stream,
                    frame,
                    payload,
                });
                wire
            }
            1 => {
                let seq = 10_000 + idx * 17;
                let data_len = 307 + ((idx as usize * 97) % 691);
                let data: Vec<u8> = (0..data_len)
                    .map(|j| (((idx as usize).wrapping_mul(31).wrapping_add(j * 13)) & 0xff) as u8)
                    .collect();
                let wire = encode_output(stream, seq, &data);
                let payload = wire[HEADER_LEN..].to_vec();
                expected.push_back(ExpectedWire::Output {
                    stream,
                    seq,
                    data,
                    payload,
                });
                wire
            }
            _ => {
                let count = match (idx / 3) % 4 {
                    0 => 1u16,
                    1 => CELLS_INFLIGHT_WINDOW,
                    2 => 513,
                    _ => u16::MAX,
                };
                let wire = encode_frame_ack(stream, count);
                let payload = wire[HEADER_LEN..].to_vec();
                expected.push_back(ExpectedWire::FrameAck {
                    stream,
                    count,
                    payload,
                });
                wire
            }
        };
        max_frame_wire_len = max_frame_wire_len.max(wire.len());
        wire_stream.extend_from_slice(&wire);
    }
    assert!(
        wire_stream.len() >= 220 * 1024,
        "expected >220 KiB compaction corpus, built {} B",
        wire_stream.len()
    );

    let total_expected_frames = expected.len();
    // Keeping pending() > max_frame_wire_len while popping one frame per step guarantees that
    // FrameDecoder::start never resets via the `start == buf.len()` shortcut before EOF, so every
    // >64 KiB boundary exercises the live `buf.drain(..self.start)` compaction path with unread
    // frame bytes straddling the compaction offset.
    let keep_pending = max_frame_wire_len + 1;

    let mut clock = SimClock::new();
    let mut net = SimNet::new();
    let pair = setup_local_pair(&mut net);
    net.set_faults(NetFaults {
        short_io: true,
        ..NetFaults::none()
    });
    let poller = SimPoll::new(&mut net);
    poller
        .register(&mut net, pair.client_fd, Interest::READABLE.edge())
        .expect("register compaction reader");

    let mut decoder = FrameDecoder::default();
    let mut shadow_buf_len: usize = 0;
    let mut shadow_start: usize = 0;
    let mut compactions: usize = 0;
    let mut tx_off: usize = 0;
    let mut shutdown_sent = false;
    let mut saw_eof = false;
    let mut recv_buf = [0u8; 384];

    let verify_frame = |wf: termd_client::frame::Frame, exp: ExpectedWire, idx: usize| match exp {
        ExpectedWire::Cells {
            stream,
            frame,
            payload,
        } => {
            assert_eq!(wf.ty, ty::CELLS, "frame {idx}: wrong ty");
            assert_eq!(wf.stream, stream, "frame {idx}: wrong stream");
            assert_eq!(wf.payload, payload, "frame {idx}: CELLS payload mismatch");
            assert_eq!(
                decode_cells(&wf.payload),
                Ok(frame),
                "frame {idx}: decoded CellsFrame mismatch"
            );
        }
        ExpectedWire::Output {
            stream,
            seq,
            data,
            payload,
        } => {
            assert_eq!(wf.ty, ty::OUTPUT, "frame {idx}: wrong ty");
            assert_eq!(wf.stream, stream, "frame {idx}: wrong stream");
            assert_eq!(wf.payload, payload, "frame {idx}: OUTPUT payload mismatch");
            assert_eq!(
                parse_output(&wf.payload),
                Some((seq, data.as_slice())),
                "frame {idx}: parse_output mismatch"
            );
        }
        ExpectedWire::FrameAck {
            stream,
            count,
            payload,
        } => {
            assert_eq!(wf.ty, ty::FRAME_ACK, "frame {idx}: wrong ty");
            assert_eq!(wf.stream, stream, "frame {idx}: wrong stream");
            assert_eq!(
                wf.payload, payload,
                "frame {idx}: FRAME_ACK payload mismatch"
            );
            assert_eq!(
                parse_frame_ack(&wf.payload),
                Some(count),
                "frame {idx}: parse_frame_ack mismatch"
            );
        }
    };

    let mut decoded_count: usize = 0;
    const MAX_COMPACTION_STEPS: usize = 16_384;
    for _ in 0..MAX_COMPACTION_STEPS {
        if tx_off < wire_stream.len() {
            let end = (tx_off + 1024).min(wire_stream.len());
            match simnet_send_io(
                &mut net,
                pair.daemon_fd,
                &wire_stream[tx_off..end],
                clock.now_ns(),
                &mut tape,
            ) {
                Ok(n) => {
                    assert!(n > 0, "compaction send returned 0 bytes at offset {tx_off}");
                    tx_off += n;
                }
                Err(e) if e.kind() == io::ErrorKind::WouldBlock => {}
                Err(e) => panic!("unexpected compaction send error: {e}"),
            }
        } else if !shutdown_sent {
            net.shutdown_write(pair.daemon_fd, clock.now_ns(), &mut tape)
                .expect("shutdown_write");
            shutdown_sent = true;
        }

        let _ = poller.poll(&mut net, &mut clock, Some(1_000_000));

        match simnet_recv_io(
            &mut net,
            pair.client_fd,
            &mut recv_buf,
            clock.now_ns(),
            &mut tape,
        ) {
            Ok(0) => {
                saw_eof = true;
                break;
            }
            Ok(n) => {
                assert_eq!(decoder.pending(), shadow_buf_len - shadow_start);
                if shadow_start > 0 && shadow_start == shadow_buf_len {
                    shadow_buf_len = 0;
                    shadow_start = 0;
                } else if shadow_start > 64 * 1024 && shadow_start * 2 > shadow_buf_len {
                    shadow_buf_len -= shadow_start;
                    shadow_start = 0;
                    compactions += 1;
                }
                shadow_buf_len += n;
                decoder.feed(&recv_buf[..n]);
                assert_eq!(decoder.pending(), shadow_buf_len - shadow_start);
            }
            Err(e) if e.kind() == io::ErrorKind::WouldBlock => {}
            Err(e) => panic!("unexpected compaction recv error: {e}"),
        }

        if decoder.pending() > keep_pending {
            let wf = decoder
                .next_frame()
                .expect("FrameDecoder error during compaction stream")
                .expect("pending > max_frame_wire_len must yield a whole frame");
            shadow_start += HEADER_LEN + wf.payload.len();
            assert_eq!(decoder.pending(), shadow_buf_len - shadow_start);
            assert!(
                decoder.pending() > 0,
                "expected unread bytes straddling after bounded pop"
            );
            let exp = expected
                .pop_front()
                .expect("decoded more frames than encoded");
            verify_frame(wf, exp, decoded_count);
            decoded_count += 1;
        }
    }
    assert!(
        saw_eof,
        "compaction stream did not reach EOF within {MAX_COMPACTION_STEPS} steps (tx_off={tx_off}/{})",
        wire_stream.len()
    );
    assert_eq!(tx_off, wire_stream.len());

    // Drain remaining buffered frames after EOF with an explicit step bound.
    let mut eof_drain_settled = false;
    for _ in 0..MAX_IO_STEPS {
        match decoder
            .next_frame()
            .expect("FrameDecoder error during EOF drain")
        {
            Some(wf) => {
                shadow_start += HEADER_LEN + wf.payload.len();
                assert_eq!(decoder.pending(), shadow_buf_len - shadow_start);
                let exp = expected
                    .pop_front()
                    .expect("decoded more frames than encoded during EOF drain");
                verify_frame(wf, exp, decoded_count);
                decoded_count += 1;
            }
            None => {
                eof_drain_settled = true;
                break;
            }
        }
    }
    assert!(
        eof_drain_settled,
        "FrameDecoder EOF drain exceeded {MAX_IO_STEPS} steps"
    );
    assert_eq!(decoder.pending(), 0);
    assert!(expected.is_empty());
    assert_eq!(decoded_count, total_expected_frames);
    assert!(
        compactions >= 3,
        "expected >= 3 FrameDecoder >64 KiB compactions with unread bytes, observed {compactions}"
    );
}

// ── Test 5: real termd_client::InflightWindow direct Tape PBT against u64 reference oracle ────

/// Mathematical reference oracle for [`InflightWindow`] using `u64` arithmetic so any `u16`/`u32`
/// overflow, truncation, or wrap bug in production is caught immediately.
struct InflightWindowRef {
    available: u64,
}

impl InflightWindowRef {
    const CAP: u64 = InflightWindow::CAPACITY as u64;

    fn from_available(avail: u16) -> Self {
        Self {
            available: u64::from(avail).min(Self::CAP),
        }
    }

    fn on_send(&mut self) {
        self.available = self.available.saturating_sub(1);
    }

    fn on_ack(&mut self, acked: u32) {
        self.available = (self.available + u64::from(acked)).min(Self::CAP);
    }

    fn on_suspend(&mut self) {
        self.available = 0;
    }

    fn on_unsuspend(&mut self) {
        self.available = Self::CAP;
    }

    fn reset(&mut self) {
        self.available = Self::CAP;
    }
}

fn register_inflight_window_reach_expectations(rt: &mut ReachTracker) {
    for name in [
        "window_matches_ref",
        "window_conservation",
        "window_can_send_iff_open",
        "window_within_capacity",
    ] {
        rt.expect(ReachKind::Always, name);
    }
    for name in [
        "window_init_new",
        "window_init_suspended",
        "window_init_with_available_clamped",
        "window_send_drains_to_zero",
        "window_send_saturates_at_zero",
        "window_ack_zero_noop",
        "window_ack_partial_reopen",
        "window_ack_caps_at_capacity",
        "window_ack_u16_overflow_boundary",
        "window_ack_u32_max_no_wrap",
        "window_suspend_closes_open",
        "window_unsuspend_restores_full",
        "window_reset_restores_full",
    ] {
        rt.expect(ReachKind::Sometimes, name);
    }
}

fn check_inflight_window_step(w: InflightWindow, r: &InflightWindowRef, reach: &mut ReachTracker) {
    reach.always(
        "window_matches_ref",
        u64::from(w.available()) == r.available,
    );
    reach.always(
        "window_conservation",
        w.available().checked_add(w.in_flight()) == Some(InflightWindow::CAPACITY),
    );
    reach.always(
        "window_can_send_iff_open",
        w.can_send() == (w.available() > 0),
    );
    reach.always(
        "window_within_capacity",
        w.available() <= InflightWindow::CAPACITY && w.in_flight() <= InflightWindow::CAPACITY,
    );
}

fn run_inflight_window_pbt_trial(tape: &mut Tape, reach: &mut ReachTracker) -> bool {
    let (mut w, mut r) = match tape.pick(3) {
        0 => {
            reach.sometimes("window_init_new", true);
            let w = InflightWindow::new();
            reach.always("window_matches_ref", w == InflightWindow::default());
            (
                w,
                InflightWindowRef::from_available(InflightWindow::CAPACITY),
            )
        }
        1 => {
            reach.sometimes("window_init_suspended", true);
            (
                InflightWindow::suspended(),
                InflightWindowRef::from_available(0),
            )
        }
        _ => {
            let init_avail = match tape.pick(8) {
                0 => 0,
                1 => 1,
                2 => 2,
                3 => InflightWindow::CAPACITY,
                4 => InflightWindow::CAPACITY + 1,
                5 => InflightWindow::CAPACITY + 100,
                6 => u16::MAX,
                _ => tape.uint_span(0, 16) as u16,
            };
            if init_avail > InflightWindow::CAPACITY {
                reach.sometimes("window_init_with_available_clamped", true);
            }
            (
                InflightWindow::with_available(init_avail),
                InflightWindowRef::from_available(init_avail),
            )
        }
    };
    check_inflight_window_step(w, &r, reach);

    let op_mask = swarm_mask(tape, 6);
    let steps = tape.uint_span(24, 64) as usize;

    for _ in 0..steps {
        let before = w.available();
        match op_mask.pick_enabled(tape).unwrap_or(0) {
            0 => {
                w.on_send();
                r.on_send();
                if before > 0 && w.available() == 0 {
                    reach.sometimes("window_send_drains_to_zero", true);
                } else if before == 0 && w.available() == 0 {
                    reach.sometimes("window_send_saturates_at_zero", true);
                }
            }
            1 => {
                let acked = tape.uint_span(0, 6) as u32;
                w.on_ack(acked);
                r.on_ack(acked);
                if acked == 0 {
                    reach.sometimes("window_ack_zero_noop", w.available() == before);
                } else if before == 0
                    && w.available() > 0
                    && w.available() < InflightWindow::CAPACITY
                {
                    reach.sometimes("window_ack_partial_reopen", true);
                }
                if u64::from(before) + u64::from(acked) > u64::from(InflightWindow::CAPACITY)
                    && w.available() == InflightWindow::CAPACITY
                {
                    reach.sometimes("window_ack_caps_at_capacity", true);
                }
            }
            2 => {
                let acked = match tape.pick(7) {
                    0 => u32::from(u16::MAX),
                    1 => u32::from(u16::MAX) + 1,
                    2 => u32::from(u16::MAX) + 2,
                    3 => 1u32 << 20,
                    4 => u32::MAX - 1,
                    5 => u32::MAX,
                    _ => tape.uint_span(0, u64::from(u32::MAX)) as u32,
                };
                w.on_ack(acked);
                r.on_ack(acked);
                if before < InflightWindow::CAPACITY && acked == u32::from(u16::MAX) + 1 {
                    reach.sometimes(
                        "window_ack_u16_overflow_boundary",
                        w.available() == InflightWindow::CAPACITY,
                    );
                }
                if before < InflightWindow::CAPACITY && acked == u32::MAX {
                    reach.sometimes(
                        "window_ack_u32_max_no_wrap",
                        w.available() == InflightWindow::CAPACITY,
                    );
                }
                if u64::from(before) + u64::from(acked) > u64::from(InflightWindow::CAPACITY)
                    && w.available() == InflightWindow::CAPACITY
                {
                    reach.sometimes("window_ack_caps_at_capacity", true);
                }
            }
            3 => {
                w.on_suspend();
                r.on_suspend();
                if before > 0 && w.available() == 0 {
                    reach.sometimes("window_suspend_closes_open", true);
                }
            }
            4 => {
                w.on_unsuspend();
                r.on_unsuspend();
                if before == 0 && w.available() == InflightWindow::CAPACITY {
                    reach.sometimes("window_unsuspend_restores_full", true);
                }
            }
            _ => {
                w.reset();
                r.reset();
                if before < InflightWindow::CAPACITY && w.available() == InflightWindow::CAPACITY {
                    reach.sometimes("window_reset_restores_full", true);
                }
            }
        }
        check_inflight_window_step(w, &r, reach);
        if reach.failed() {
            return false;
        }
    }

    !reach.failed()
}

/// Promise: real [`termd_client::InflightWindow`] preserves `available() + in_flight() == CAPACITY`
/// and `can_send() == (available() > 0)` across every sequence of sends, `0..=u32::MAX` ack
/// floods, suspends, unsuspends, and resets, saturating cleanly at `0` and `CAPACITY` without
/// underflow, `u16` truncation, or `u32::MAX` wraparound.
///
/// Scope note: [`InflightWindow`] owns this pure sliding-window state machine; `VIEW`
/// non-consumption and pre-suspend ack filtering live in `g3d-termd/src/owner.rs` (covered by
/// `g3d-termd`'s integration suite), and client `FRAME_ACK` emission lives in `SessionWorker`
/// (covered by `verify_worker.rs`).
///
/// Method: ShortLex + Groce swarm-masked `Tape` PBT with `ReachTracker` driving real
/// [`termd_client::InflightWindow`] directly against a `u64` mathematical reference model.
#[test]
fn inflight_window_saturates_and_recovers_across_suspend_ack_flood_and_reset() {
    assert_eq!(InflightWindow::CAPACITY, CELLS_INFLIGHT_WINDOW);
    assert_eq!(InflightWindow::CAPACITY, 3);

    let mut campaign_reach = ReachTracker::new();
    register_inflight_window_reach_expectations(&mut campaign_reach);

    let opts = TrialOptions {
        name: "inflight_window_pbt".to_owned(),
        seed: 0x1F10_0003,
        trials: 256,
        shrink_replays: 256,
        ..TrialOptions::default()
    };

    let proof = check(&opts, |tape| {
        let mut trial_reach = ReachTracker::new();
        let ok = run_inflight_window_pbt_trial(tape, &mut trial_reach);
        if !tape.is_rejected() {
            campaign_reach.merge(&trial_reach);
        }
        ok && !trial_reach.failed()
    });
    proof.assert_ok();
    campaign_reach.assert_all();
}

// ── Test 6: Honest counterfactual wire-corruption gate (`assert_all_break`) ──────────────────

/// Promise: Both real wire decoders (`agent_dp_wire::DataFrameReader` and
/// `termd_client::frame::FrameDecoder` / `decode_cells`) catch a single dropped byte under
/// `short_io` over `SimNet`, failing their wire-integrity oracles with shrunk `bt1_` replay
/// tokens.
///
/// Method: Fail-first `assert_all_break` counterfactual gate injecting a 1-byte short-write drop
/// into the `SimNet` transport shim against both real production wire decoders (zero stand-in
/// copies or fake production mutants).
#[test]
fn wire_decoders_catch_short_io_byte_drops_and_emit_shrunk_bt1_witnesses() {
    let base_opts = |name: &str, trials: u64| TrialOptions {
        name: name.to_owned(),
        seed: 0xB4EA_6A7E,
        trials,
        shrink_replays: 96,
        ..TrialOptions::default()
    };

    // Baseline sanity: uncorrupted SimNet runs pass cleanly before injecting transport faults.
    let mut clean_dp_tmpl = ReachTracker::new();
    clean_dp_tmpl.expect(ReachKind::Always, "dp_wire_integrity");
    simulate(&base_opts("dp_clean_base", 8), &clean_dp_tmpl, |t, rt| {
        let _ = run_dp_simnet_trial(t, rt, WireFault::None);
    })
    .verdict
    .assert_ok();

    let mut clean_cells_tmpl = ReachTracker::new();
    clean_cells_tmpl.expect(ReachKind::Always, "cells_window_liveness");
    clean_cells_tmpl.expect(ReachKind::Always, "cells_frame_ack_conservation");
    clean_cells_tmpl.expect(ReachKind::Always, "cells_window_bounds");
    clean_cells_tmpl.expect(ReachKind::Always, "cells_frame_decode_ok");
    simulate(
        &base_opts("cells_clean_base", 8),
        &clean_cells_tmpl,
        |t, rt| {
            let _ = run_cells_simnet_trial(t, rt, WireFault::None, false);
        },
    )
    .verdict
    .assert_ok();

    // Counterfactual 1: Dropping 1 byte under short_io corrupts DataFrameReader / wire integrity.
    let m1_dp = simulate(
        &base_opts("fault_dp_drop_byte", 16),
        &clean_dp_tmpl,
        |t, rt| {
            let _ = run_dp_simnet_trial(t, rt, WireFault::DropByteUnderShortIo);
        },
    );

    // Counterfactual 2: Dropping 1 byte under short_io corrupts g3d-wire FrameDecoder / CELLS.
    let mut m2_cells_tmpl = ReachTracker::new();
    m2_cells_tmpl.expect(ReachKind::Always, "cells_frame_decode_ok");
    let m2_cells = simulate(
        &base_opts("fault_cells_drop_byte", 16),
        &m2_cells_tmpl,
        |t, rt| {
            let _ = run_cells_simnet_trial(t, rt, WireFault::DropByteUnderShortIo, false);
        },
    );

    let verdicts = [
        breaks(
            "dp_drop_byte_under_short_io",
            &m1_dp.verdict,
            BreakOptions::default()
                .op("reach")
                .kind(FailureKind::Reach {
                    kind: ReachKind::Always,
                    name: "dp_wire_integrity".to_owned(),
                }),
        ),
        breaks(
            "cells_drop_byte_under_short_io",
            &m2_cells.verdict,
            BreakOptions::default()
                .op("reach")
                .kind(FailureKind::Reach {
                    kind: ReachKind::Always,
                    name: "cells_frame_decode_ok".to_owned(),
                }),
        ),
    ];

    assert_all_break(&verdicts);
    for v in &verdicts {
        match v {
            glyph_verify::break_gate::BreakVerdict::Caught { token, mutant, .. } => {
                let tok = token
                    .as_deref()
                    .unwrap_or_else(|| panic!("{mutant} must emit a shrunk bt1_ token"));
                let rp = decode_token(tok)
                    .unwrap_or_else(|e| panic!("{mutant} emitted invalid bt1_ token: {e}"));
                assert!(!rp.suite.is_empty(), "{mutant} token must carry suite name");
            }
            other => panic!("unexpected verdict after assert_all_break: {other:?}"),
        }
    }
}
