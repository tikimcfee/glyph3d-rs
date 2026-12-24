//! Deterministic in-memory virtual sockets (`SimNet`) and virtual-clock readiness poller
//! (`SimPoll`) with directional/symmetric partitions, latency/jitter delivery queues, and
//! tape-driven short-I/O / `EAGAIN` / `ECONNRESET` / drop / reorder fault injection.
//!
//! Adapted from `anomalyco/blood` (`std/sim/net.blood`, MIT).
//!
//! Every fault draw routes through [`ChoiceSource`] such that **choice `0` is always the
//! healthy / full-I/O / zero-jitter / in-order / no-fault path**, preserving automatic ShortLex
//! shrinking when driven by a choice tape.

use std::collections::{BTreeMap, VecDeque};
use std::fmt;

use crate::env::{ChoiceSource, SimClock};
use crate::error::{SimIoError, SimIoKind, SimResult};

/// First synthetic socket descriptor allocated by [`SimNet`] (distinct from stdio `0..=2` and
/// `SimFs` descriptors `3..`).
pub const SIMNET_FD_BASE: i32 = 100;

/// First ephemeral port assigned deterministically when `listen`, `connect`, or `bind_dgram`
/// requests port `0`.
pub const SIMNET_EPHEMERAL_BASE: u16 = 49152;

/// Loopback IPv4 address (`127.0.0.1`) in host byte order.
pub const SIMNET_LOOPBACK: u32 = 0x7f00_0001;

/// Loopback IPv6 address (`::1`).
pub const SIMNET_LOOPBACK_V6: [u8; 16] = [0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 1];

const UNSPECIFIED_V6: [u8; 16] = [0; 16];
const DEFAULT_BACKLOG: usize = 128;
const MAX_UDP_V4_PAYLOAD: usize = 65_507;
const MAX_UDP_V6_PAYLOAD: usize = 65_527;
const MAX_LOCAL_DGRAM_PAYLOAD: usize = 65_536;

/// One IPv4 endpoint matcher (`addr == 0` matches any address; `port == 0` matches any port).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct Endpoint {
    pub addr: u32,
    pub port: u16,
}

impl Endpoint {
    /// Wildcard endpoint matching every IPv4 address and port.
    #[must_use]
    pub const fn any() -> Self {
        Self { addr: 0, port: 0 }
    }

    /// Endpoint matching any port on IPv4 host `addr`.
    #[must_use]
    pub const fn host(addr: u32) -> Self {
        Self { addr, port: 0 }
    }

    /// Exact `(addr, port)` endpoint (`0` in either field acts as wildcard).
    #[must_use]
    pub const fn of(addr: u32, port: u16) -> Self {
        Self { addr, port }
    }

    /// Loopback (`127.0.0.1`) endpoint on `port` (`0` matches any loopback port).
    #[must_use]
    pub const fn loopback(port: u16) -> Self {
        Self {
            addr: SIMNET_LOOPBACK,
            port,
        }
    }

    /// Returns `true` when this endpoint rule matches `(addr, port)` (`0` = wildcard).
    #[must_use]
    pub const fn matches(self, addr: u32, port: u16) -> bool {
        (self.addr == 0 || self.addr == addr) && (self.port == 0 || self.port == port)
    }
}

/// Simulated socket address across IPv4, IPv6, and named local (Unix-style) endpoints.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub enum SimAddr {
    V4 { addr: u32, port: u16 },
    V6 { addr: [u8; 16], port: u16 },
    Local(String),
}

impl SimAddr {
    /// Loopback IPv4 address (`127.0.0.1:port`).
    #[must_use]
    pub const fn loopback_v4(port: u16) -> Self {
        Self::V4 {
            addr: SIMNET_LOOPBACK,
            port,
        }
    }

    /// Loopback IPv6 address (`[::1]:port`).
    #[must_use]
    pub const fn loopback_v6(port: u16) -> Self {
        Self::V6 {
            addr: SIMNET_LOOPBACK_V6,
            port,
        }
    }

    /// Unspecified IPv4 address (`0.0.0.0:port`).
    #[must_use]
    pub const fn unspecified_v4(port: u16) -> Self {
        Self::V4 { addr: 0, port }
    }

    /// Unspecified IPv6 address (`[::]:port`).
    #[must_use]
    pub const fn unspecified_v6(port: u16) -> Self {
        Self::V6 {
            addr: UNSPECIFIED_V6,
            port,
        }
    }

    /// Named local endpoint (virtual Unix domain socket address).
    #[must_use]
    pub fn local(name: impl Into<String>) -> Self {
        Self::Local(name.into())
    }

    /// Port number for IPv4/IPv6 addresses, or `0` for [`SimAddr::Local`].
    #[must_use]
    pub const fn port(&self) -> u16 {
        match *self {
            Self::V4 { port, .. } | Self::V6 { port, .. } => port,
            Self::Local(_) => 0,
        }
    }

    const fn same_family(&self, other: &Self) -> bool {
        matches!(
            (self, other),
            (Self::V4 { .. }, Self::V4 { .. })
                | (Self::V6 { .. }, Self::V6 { .. })
                | (Self::Local(_), Self::Local(_))
        )
    }
}

impl fmt::Display for SimAddr {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::V4 { addr, port } => write!(
                f,
                "{}.{}.{}.{}:{port}",
                (addr >> 24) & 0xff,
                (addr >> 16) & 0xff,
                (addr >> 8) & 0xff,
                addr & 0xff,
            ),
            Self::V6 { addr, port } => {
                if *addr == SIMNET_LOOPBACK_V6 {
                    write!(f, "[::1]:{port}")
                } else if *addr == UNSPECIFIED_V6 {
                    write!(f, "[::]:{port}")
                } else {
                    write!(f, "[")?;
                    for i in 0..8 {
                        if i > 0 {
                            write!(f, ":")?;
                        }
                        let seg = u16::from_be_bytes([addr[i * 2], addr[i * 2 + 1]]);
                        write!(f, "{seg:x}")?;
                    }
                    write!(f, "]:{port}")
                }
            }
            Self::Local(name) => write!(f, "local:{name}"),
        }
    }
}

/// Socket transport kind.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum SockKind {
    Stream,
    Datagram,
}

/// One directional IPv4 partition rule blocking traffic from `from` to `to`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct Partition {
    pub from: Endpoint,
    pub to: Endpoint,
}

/// One directional local-address partition rule blocking traffic from `from` to `to`.
/// An empty string in `from` or `to` acts as a wildcard matching any local address.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct LocalPartition {
    pub from: String,
    pub to: String,
}

/// Tape-driven fault injection knobs for [`SimNet`].
///
/// Every fault draw routes through [`ChoiceSource`] such that choice `0` always selects the
/// healthy / full-I/O / zero-jitter / in-order / no-fault path.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct NetFaults {
    /// When `true`, caps individual stream transfers (`send` / `recv`) via `0 => full`,
    /// `1 => 1 byte`, `2 => half`, `3 => 1 + pick(avail)`. Never truncates datagrams (datagram
    /// `send_to` is atomic and `recv_from` only truncates on caller `max_len`).
    pub short_io: bool,
    /// Injects transient [`SimIoKind::WouldBlock`] on nonblocking operations (`0` = off, `1` =
    /// always, `>= 2` = 1-in-N with choice `0` healthy).
    pub eagain_one_in: u64,
    /// Injects [`SimIoKind::ConnectionReset`] and resets the socket (`0` = off, `1` = always,
    /// `>= 2` = 1-in-N with choice `0` healthy).
    pub reset_one_in: u64,
    /// Base one-way delivery latency in nanoseconds.
    pub base_delay_ns: u64,
    /// Maximum uniform delivery jitter added to `base_delay_ns` (choice `0` = zero jitter).
    pub max_jitter_ns: u64,
    /// Drops sent datagrams on the wire (`0` = off, `1` = always, `>= 2` = 1-in-N with choice `0`
    /// healthy). Applies ONLY to datagram sockets (`send_to` / connected datagram `send`), never
    /// to TCP stream `send`.
    pub drop_one_in: u64,
    /// Forces [`SimIoKind::TimedOut`] on stream `connect` / `connect_nonblocking`.
    pub connect_timeout_one_in: u64,
    /// Reorders datagrams by delaying or swapping delivery order (`0` = off, `1` = always,
    /// `>= 2` = 1-in-N with choice `0` in-order). Never reorders TCP streams.
    pub reorder_one_in: u64,
}

impl NetFaults {
    /// Clean network with zero injected faults and immediate zero-delay delivery.
    #[must_use]
    pub const fn none() -> Self {
        Self {
            short_io: false,
            eagain_one_in: 0,
            reset_one_in: 0,
            base_delay_ns: 0,
            max_jitter_ns: 0,
            drop_one_in: 0,
            connect_timeout_one_in: 0,
            reorder_one_in: 0,
        }
    }
}

/// Readiness interest registration for virtual-clock polling.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Interest {
    pub readable: bool,
    pub writable: bool,
    pub edge_triggered: bool,
}

impl Interest {
    /// Level-triggered readable interest.
    pub const READABLE: Self = Self {
        readable: true,
        writable: false,
        edge_triggered: false,
    };

    /// Level-triggered writable interest.
    pub const WRITABLE: Self = Self {
        readable: false,
        writable: true,
        edge_triggered: false,
    };

    /// Level-triggered readable and writable interest.
    pub const BOTH: Self = Self {
        readable: true,
        writable: true,
        edge_triggered: false,
    };

    /// Enable edge-triggered notification semantics on this interest mask.
    #[must_use]
    pub const fn edge(self) -> Self {
        Self {
            edge_triggered: true,
            ..self
        }
    }

    /// Returns `true` when neither `readable` nor `writable` is requested.
    #[must_use]
    pub const fn is_empty(self) -> bool {
        !self.readable && !self.writable
    }
}

/// Readiness flags reported for one descriptor by [`SimNet::poll`].
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct ReadySet {
    pub readable: bool,
    pub writable: bool,
    pub hangup: bool,
    pub error: bool,
}

impl ReadySet {
    /// Returns `true` when no readiness flags are set.
    #[must_use]
    pub const fn is_empty(self) -> bool {
        !self.readable && !self.writable && !self.hangup && !self.error
    }

    const fn has_rising_edge(self, prev: Self) -> bool {
        (self.readable && !prev.readable)
            || (self.writable && !prev.writable)
            || (self.hangup && !prev.hangup)
            || (self.error && !prev.error)
    }
}

/// One event returned by [`SimNet::poll`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PollEvent {
    pub fd: i32,
    pub ready: ReadySet,
}

/// Metadata accompanying a datagram received via [`SimNet::recv_from`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DatagramInfo {
    pub src: SimAddr,
    pub truncated: bool,
}

/// Lightweight handle to a virtual-clock readiness poller owned by a [`SimNet`].
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct SimPoll {
    id: u64,
}

impl SimPoll {
    /// Create a new virtual-clock poller registered inside `net`.
    #[must_use]
    pub fn new(net: &mut SimNet) -> Self {
        Self {
            id: net.create_poller(),
        }
    }

    /// Underlying poller identifier.
    #[must_use]
    pub const fn id(self) -> u64 {
        self.id
    }

    /// Register `fd` with `interest` on this poller.
    pub fn register(self, net: &mut SimNet, fd: i32, interest: Interest) -> SimResult<()> {
        net.poll_register(self.id, fd, interest)
    }

    /// Update `interest` for an existing registration of `fd`.
    pub fn modify(self, net: &mut SimNet, fd: i32, interest: Interest) -> SimResult<()> {
        net.poll_modify(self.id, fd, interest)
    }

    /// Remove `fd` from this poller.
    pub fn deregister(self, net: &mut SimNet, fd: i32) -> SimResult<()> {
        net.poll_deregister(self.id, fd)
    }

    /// Wait for readiness events, advancing `clock` directly to in-flight delivery or timeout.
    pub fn poll(
        self,
        net: &mut SimNet,
        clock: &mut SimClock,
        timeout_ns: Option<u64>,
    ) -> SimResult<Vec<PollEvent>> {
        net.poll(self.id, clock, timeout_ns)
    }

    /// Close this poller and drop all of its registrations and edge marks.
    pub fn close(self, net: &mut SimNet) {
        net.close_poller(self.id);
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct SimPeer {
    fd: i32,
    gen: u64,
}

#[derive(Clone, Debug)]
enum InFlightKind {
    Data(Vec<u8>),
    Datagram {
        src: SimAddr,
        from_wildcard: bool,
        bytes: Vec<u8>,
        reorder_on_deliver: bool,
    },
    Eof,
    Reset,
    ConnectComplete,
}

#[derive(Clone, Debug)]
struct InFlightChunk {
    dst_fd: i32,
    dst_gen: u64,
    src_addr: SimAddr,
    dst_addr: SimAddr,
    deliver_at_ns: u64,
    seq: u64,
    kind: InFlightKind,
}

#[derive(Clone, Debug)]
struct QueuedDatagram {
    src: SimAddr,
    from_wildcard: bool,
    bytes: Vec<u8>,
    defer_one: bool,
}

#[derive(Clone, Debug)]
struct ListenState {
    addr: SimAddr,
    backlog_cap: usize,
    pending: VecDeque<SimPeer>,
}

#[derive(Clone, Debug)]
struct ConnState {
    local_addr: SimAddr,
    peer_addr: SimAddr,
    peer: Option<SimPeer>,
    rx: Vec<u8>,
    rx_pos: usize,
    peer_eof: bool,
    write_shut: bool,
    reset: bool,
    last_tx_deliver_ns: u64,
    connect_pending: bool,
    connect_err: Option<SimIoKind>,
}

impl ConnState {
    fn new(
        local_addr: SimAddr,
        peer_addr: SimAddr,
        peer: Option<SimPeer>,
        now_ns: u64,
        connect_pending: bool,
    ) -> Self {
        Self {
            local_addr,
            peer_addr,
            peer,
            rx: Vec::new(),
            rx_pos: 0,
            peer_eof: false,
            write_shut: false,
            reset: false,
            last_tx_deliver_ns: now_ns,
            connect_pending,
            connect_err: None,
        }
    }

    const fn rx_available(&self) -> usize {
        self.rx.len().saturating_sub(self.rx_pos)
    }

    fn take_rx(&mut self, len: usize) -> Vec<u8> {
        let end = self.rx_pos + len;
        let out = self.rx[self.rx_pos..end].to_vec();
        self.rx_pos = end;
        let rlen = self.rx.len();
        if self.rx_pos >= rlen {
            self.rx.clear();
            self.rx_pos = 0;
        } else if self.rx_pos >= (rlen >> 1) {
            self.rx.drain(..self.rx_pos);
            self.rx_pos = 0;
        }
        out
    }
}

#[derive(Clone, Debug)]
struct DgramState {
    local_addr: SimAddr,
    peer: Option<SimAddr>,
    rx_queue: VecDeque<QueuedDatagram>,
}

#[derive(Clone, Debug)]
enum SockRole {
    Listening(ListenState),
    Connected(ConnState),
    Datagram(DgramState),
}

#[derive(Clone, Debug)]
struct SimSocket {
    gen: u64,
    role: SockRole,
    nonblocking: bool,
    rx_edge_rev: u64,
    tx_edge_rev: u64,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct EdgeMark {
    gen: u64,
    ready: ReadySet,
    rx_edge_rev: u64,
    tx_edge_rev: u64,
}

#[derive(Clone, Copy, Debug)]
struct PollEntry {
    gen: u64,
    interest: Interest,
    last_edge: Option<EdgeMark>,
}

#[derive(Clone, Debug, Default)]
struct PollerState {
    regs: BTreeMap<i32, PollEntry>,
}

#[derive(Clone, Copy, Debug)]
struct SendDecision {
    short_limit: usize,
    inject_eagain: bool,
    inject_reset: bool,
    drop_chunk: bool,
    delay_ns: u64,
    reorder: bool,
}

#[derive(Clone, Copy, Debug)]
struct RecvDecision {
    short_limit: usize,
    inject_eagain: bool,
    inject_reset: bool,
}

#[derive(Clone, Debug)]
struct ResetEmit {
    dst_fd: i32,
    dst_gen: u64,
    src_addr: SimAddr,
    dst_addr: SimAddr,
    deliver_at: u64,
}

#[derive(Clone, Copy, Debug)]
enum EphemeralKind {
    TcpV4 { addr: u32 },
    UdpV4 { addr: u32 },
    TcpV6 { addr: [u8; 16] },
    UdpV6 { addr: [u8; 16] },
}

/// Complete deterministic in-memory virtual network supporting IPv4, IPv6, and named local
/// stream/datagram sockets plus virtual-clock level/edge-triggered readiness polling.
#[derive(Clone, Debug)]
pub struct SimNet {
    sockets: Vec<Option<SimSocket>>,
    first_free: usize,
    in_flight: Vec<InFlightChunk>,
    min_deliver_at_ns: u64,
    partitions: Vec<Partition>,
    local_partitions: Vec<LocalPartition>,
    pollers: BTreeMap<u64, PollerState>,
    next_ephemeral_v4: u16,
    next_ephemeral_v6: u16,
    next_udp_ephemeral_v4: u16,
    next_udp_ephemeral_v6: u16,
    next_local_id: u64,
    next_seq: u64,
    next_gen: u64,
    next_poller_id: u64,
    faults: NetFaults,
}

impl Default for SimNet {
    fn default() -> Self {
        Self::new()
    }
}

impl SimNet {
    /// Construct an empty simulated network with clean defaults (`NetFaults::none()`).
    #[must_use]
    pub fn new() -> Self {
        Self {
            sockets: Vec::new(),
            first_free: 0,
            in_flight: Vec::new(),
            min_deliver_at_ns: u64::MAX,
            partitions: Vec::new(),
            local_partitions: Vec::new(),
            pollers: BTreeMap::new(),
            next_ephemeral_v4: SIMNET_EPHEMERAL_BASE,
            next_ephemeral_v6: SIMNET_EPHEMERAL_BASE,
            next_udp_ephemeral_v4: SIMNET_EPHEMERAL_BASE,
            next_udp_ephemeral_v6: SIMNET_EPHEMERAL_BASE,
            next_local_id: 1,
            next_seq: 0,
            next_gen: 1,
            next_poller_id: 1,
            faults: NetFaults::none(),
        }
    }

    // -------------------------------------------------------------------------
    // Faults, Partitions, Delivery & Inspection
    // -------------------------------------------------------------------------

    /// Current fault injection configuration.
    #[must_use]
    pub const fn faults(&self) -> NetFaults {
        self.faults
    }

    /// Replace the active fault injection configuration.
    pub fn set_faults(&mut self, faults: NetFaults) {
        self.faults = faults;
    }

    /// Install a directional IPv4 partition blocking traffic from `from` to `to`.
    pub fn partition(&mut self, from: Endpoint, to: Endpoint) {
        let rule = Partition { from, to };
        if !self.partitions.contains(&rule) {
            self.partitions.push(rule);
        }
    }

    /// Install a symmetric IPv4 partition blocking traffic in both directions between `a` and `b`.
    pub fn partition_both(&mut self, a: Endpoint, b: Endpoint) {
        self.partition(a, b);
        self.partition(b, a);
    }

    /// Remove the directional IPv4 partition rule `(from -> to)`.
    pub fn heal(&mut self, from: Endpoint, to: Endpoint) {
        let rule = Partition { from, to };
        self.partitions.retain(|p| *p != rule);
    }

    /// Remove both directional IPv4 partition rules between `a` and `b`.
    pub fn heal_both(&mut self, a: Endpoint, b: Endpoint) {
        self.heal(a, b);
        self.heal(b, a);
    }

    /// Install a directional local-address partition blocking traffic from `from` to `to`.
    /// Passing `""` for `from` or `to` matches any local address.
    pub fn partition_local(&mut self, from: &str, to: &str) {
        let rule = LocalPartition {
            from: from.to_owned(),
            to: to.to_owned(),
        };
        if !self.local_partitions.contains(&rule) {
            self.local_partitions.push(rule);
        }
    }

    /// Install a symmetric local-address partition between `a` and `b`.
    pub fn partition_local_both(&mut self, a: &str, b: &str) {
        self.partition_local(a, b);
        self.partition_local(b, a);
    }

    /// Remove the directional local-address partition rule `(from -> to)`.
    pub fn heal_local(&mut self, from: &str, to: &str) {
        self.local_partitions
            .retain(|p| !(p.from == from && p.to == to));
    }

    /// Remove both directional local-address partition rules between `a` and `b`.
    pub fn heal_local_both(&mut self, a: &str, b: &str) {
        self.heal_local(a, b);
        self.heal_local(b, a);
    }

    /// Clear all IPv4 and local-address partition rules.
    pub fn heal_all(&mut self) {
        self.partitions.clear();
        self.local_partitions.clear();
    }

    /// Returns `true` if directional traffic from `src` to `dst` is currently blocked by a
    /// partition rule.
    #[must_use]
    pub fn is_partitioned(&self, src: &SimAddr, dst: &SimAddr) -> bool {
        match (src, dst) {
            (SimAddr::V4 { addr: sa, port: sp }, SimAddr::V4 { addr: da, port: dp }) => {
                self.is_partitioned_v4(*sa, *sp, *da, *dp)
            }
            (SimAddr::Local(s), SimAddr::Local(d)) => self.is_partitioned_local(s, d),
            _ => false,
        }
    }

    /// Number of currently open sockets.
    #[must_use]
    pub fn open_socket_count(&self) -> usize {
        self.sockets.iter().filter(|s| s.is_some()).count()
    }

    /// Number of in-flight chunks/datagrams currently queued for future virtual-clock delivery.
    #[must_use]
    pub fn in_flight_count(&self) -> usize {
        self.in_flight.len()
    }

    /// Total number of active directional IPv4 and local partition rules.
    #[must_use]
    pub fn partition_count(&self) -> usize {
        self.partitions.len() + self.local_partitions.len()
    }

    /// Reset all sockets, in-flight traffic, partitions, and pollers while preserving the
    /// configured [`NetFaults`] policy (matching [`crate::SimFs::reset`]) and monotonic
    /// generation / poller-ID counters so stale handles can never collide.
    pub fn reset(&mut self) {
        let next_gen = self.next_gen;
        let next_poller_id = self.next_poller_id;
        let faults = self.faults;
        *self = Self::new();
        self.next_gen = next_gen;
        self.next_poller_id = next_poller_id;
        self.faults = faults;
    }

    /// Earliest virtual delivery timestamp among deliverable in-flight chunks targeting live
    /// sockets. Stream chunks (`Data` / `Eof`) stalled behind an active partition are skipped so
    /// polling never spins while partitioned.
    #[must_use]
    pub fn next_delivery_ns(&self) -> Option<u64> {
        let mut best: Option<u64> = None;
        for chunk in &self.in_flight {
            if !self.slot_matches(chunk.dst_fd, chunk.dst_gen) {
                continue;
            }
            if matches!(chunk.kind, InFlightKind::Data(_) | InFlightKind::Eof)
                && self.is_partitioned(&chunk.src_addr, &chunk.dst_addr)
            {
                continue;
            }
            best = Some(match best {
                Some(cur) => cur.min(chunk.deliver_at_ns),
                None => chunk.deliver_at_ns,
            });
        }
        best
    }

    /// Deliver all in-flight chunks whose `deliver_at_ns <= now_ns` in deterministic
    /// `(deliver_at_ns, seq)` order.
    ///
    /// Stream `Data` / `Eof` chunks encountering an active partition are held in `in_flight`
    /// (preserving strict TCP FIFO without byte holes) and flush automatically once healed.
    /// Datagrams are dropped when partitioned; pending `ConnectComplete` handshakes resolve to
    /// [`SimIoKind::TimedOut`] when either direction is partitioned.
    pub fn deliver_due(&mut self, now_ns: u64) {
        if self.in_flight.is_empty() || now_ns < self.min_deliver_at_ns {
            return;
        }
        let old = std::mem::take(&mut self.in_flight);
        let mut due = Vec::new();
        let mut keep = Vec::new();
        let mut next_min = u64::MAX;
        for chunk in old {
            if chunk.deliver_at_ns <= now_ns {
                due.push(chunk);
            } else {
                if chunk.deliver_at_ns < next_min {
                    next_min = chunk.deliver_at_ns;
                }
                keep.push(chunk);
            }
        }
        self.in_flight = keep;
        self.min_deliver_at_ns = next_min;
        due.sort_by_key(|c| (c.deliver_at_ns, c.seq));

        let mut stalled_streams: Vec<(i32, u64)> = Vec::new();

        for chunk in due {
            if !self.slot_matches(chunk.dst_fd, chunk.dst_gen) {
                continue;
            }
            if matches!(chunk.kind, InFlightKind::ConnectComplete) {
                self.finish_pending_connect(chunk.dst_fd, chunk.dst_gen, now_ns);
                continue;
            }
            let partitioned = self.is_partitioned(&chunk.src_addr, &chunk.dst_addr);
            if matches!(chunk.kind, InFlightKind::Data(_) | InFlightKind::Eof) {
                let dst_key = (chunk.dst_fd, chunk.dst_gen);
                if partitioned || stalled_streams.contains(&dst_key) {
                    if !stalled_streams.contains(&dst_key) {
                        stalled_streams.push(dst_key);
                    }
                    if chunk.deliver_at_ns < self.min_deliver_at_ns {
                        self.min_deliver_at_ns = chunk.deliver_at_ns;
                    }
                    self.in_flight.push(chunk);
                    continue;
                }
            } else if partitioned {
                continue;
            }
            let Some(idx) = self.slot_idx(chunk.dst_fd) else {
                continue;
            };
            if let Some(sock) = self.sockets[idx].as_mut() {
                if sock.gen != chunk.dst_gen {
                    continue;
                }
                deliver_into_socket(sock, chunk.kind);
            }
        }
    }

    // -------------------------------------------------------------------------
    // Stream Socket Lifecycle
    // -------------------------------------------------------------------------

    /// Bind and listen on `addr` (`port == 0` for IPv4/IPv6 or empty name for `Local` allocates
    /// a deterministic ephemeral endpoint). Duplicate active binds return [`SimIoKind::AddrInUse`].
    pub fn listen(&mut self, addr: SimAddr, backlog: usize) -> SimResult<i32> {
        let backlog_cap = if backlog == 0 {
            DEFAULT_BACKLOG
        } else {
            backlog
        };
        let bound_addr = match addr {
            SimAddr::V4 { addr: ip, port } => {
                let bound_port =
                    self.bind_or_alloc_port(EphemeralKind::TcpV4 { addr: ip }, port)?;
                SimAddr::V4 {
                    addr: ip,
                    port: bound_port,
                }
            }
            SimAddr::V6 { addr: ip, port } => {
                let bound_port =
                    self.bind_or_alloc_port(EphemeralKind::TcpV6 { addr: ip }, port)?;
                SimAddr::V6 {
                    addr: ip,
                    port: bound_port,
                }
            }
            SimAddr::Local(name) => {
                let bound_name = if name.is_empty() {
                    self.alloc_local_name("local")
                } else {
                    if self.local_stream_in_use(&name) {
                        return Err(SimIoError::new(
                            SimIoKind::AddrInUse,
                            format!("listen local:{name}"),
                        ));
                    }
                    name
                };
                SimAddr::Local(bound_name)
            }
        };
        let role = SockRole::Listening(ListenState {
            addr: bound_addr,
            backlog_cap,
            pending: VecDeque::new(),
        });
        let (fd, _) = self.alloc_slot(role, false);
        Ok(fd)
    }

    /// Accept the next pending incoming stream connection on `listener_fd`.
    ///
    /// Returns [`SimIoKind::WouldBlock`] if no pending peer is queued or if `eagain_one_in` fires
    /// on a nonblocking accept.
    pub fn accept(
        &mut self,
        listener_fd: i32,
        nonblocking_client: bool,
        now_ns: u64,
        choices: &mut impl ChoiceSource,
    ) -> SimResult<i32> {
        self.deliver_due(now_ns);
        let idx = self.require_slot(listener_fd)?;
        let listener_nb = self.sockets[idx]
            .as_ref()
            .ok_or_else(|| badf(listener_fd))?
            .nonblocking;
        let is_listening = matches!(
            self.sockets[idx].as_ref().map(|s| &s.role),
            Some(SockRole::Listening(_))
        );
        if !is_listening {
            return Err(SimIoError::new(
                SimIoKind::InvalidInput,
                "accept on non-listening socket",
            ));
        }

        let inject_eagain = if listener_nb || nonblocking_client {
            choices.roll_one_in(self.faults.eagain_one_in)
        } else {
            false
        };
        if inject_eagain {
            return Err(SimIoError::new(SimIoKind::WouldBlock, "accept"));
        }

        let accepted = {
            let sock = self.sockets[idx]
                .as_mut()
                .ok_or_else(|| badf(listener_fd))?;
            let SockRole::Listening(state) = &mut sock.role else {
                return Err(SimIoError::new(
                    SimIoKind::InvalidInput,
                    "accept on non-listening socket",
                ));
            };
            state
                .pending
                .pop_front()
                .ok_or_else(|| SimIoError::new(SimIoKind::WouldBlock, "accept"))?
        };

        if !self.slot_matches(accepted.fd, accepted.gen) {
            return Err(badf(accepted.fd));
        }
        if nonblocking_client {
            self.set_nonblocking(accepted.fd, true)?;
        }
        Ok(accepted.fd)
    }

    /// Synchronously connect a stream socket to `addr`.
    pub fn connect(
        &mut self,
        addr: SimAddr,
        now_ns: u64,
        choices: &mut impl ChoiceSource,
    ) -> SimResult<i32> {
        self.deliver_due(now_ns);
        let force_timeout = choices.roll_one_in(self.faults.connect_timeout_one_in);
        self.connect_with_mode(addr, now_ns, force_timeout, false)
    }

    /// Start a nonblocking stream connect to `addr`.
    ///
    /// Returns `(fd, true)` when the connection established immediately (zero delay) or
    /// `(fd, false)` when the handshake is in flight and will complete at `now_ns + delay_ns`
    /// (watch `Interest::WRITABLE` with [`SimNet::poll`] and finalize via [`SimNet::connect_finish`]).
    pub fn connect_nonblocking(
        &mut self,
        addr: SimAddr,
        now_ns: u64,
        choices: &mut impl ChoiceSource,
    ) -> SimResult<(i32, bool)> {
        self.deliver_due(now_ns);
        let force_timeout = choices.roll_one_in(self.faults.connect_timeout_one_in);
        let delay_ns = draw_delay(self.faults, choices);
        if force_timeout {
            return Err(SimIoError::new(
                SimIoKind::TimedOut,
                format!("connect {addr}"),
            ));
        }
        let deliver_at = now_ns.saturating_add(delay_ns);
        if delay_ns == 0 || deliver_at <= now_ns {
            let fd = self.connect_with_mode(addr, now_ns, false, true)?;
            return Ok((fd, true));
        }

        let local_addr = match &addr {
            SimAddr::V4 { addr: peer_ip, .. } => {
                let client_ip = v4_client_addr(*peer_ip);
                let client_port = self.alloc_ephemeral(EphemeralKind::TcpV4 { addr: client_ip })?;
                SimAddr::V4 {
                    addr: client_ip,
                    port: client_port,
                }
            }
            SimAddr::V6 { addr: peer_ip, .. } => {
                let client_ip = v6_client_addr(*peer_ip);
                let client_port = self.alloc_ephemeral(EphemeralKind::TcpV6 { addr: client_ip })?;
                SimAddr::V6 {
                    addr: client_ip,
                    port: client_port,
                }
            }
            SimAddr::Local(_) => SimAddr::Local(self.alloc_local_name("local")),
        };

        let conn = ConnState::new(local_addr.clone(), addr.clone(), None, now_ns, true);
        let (client_fd, client_gen) = self.alloc_slot(SockRole::Connected(conn), true);
        self.enqueue_or_deliver(
            client_fd,
            client_gen,
            local_addr,
            addr,
            deliver_at,
            now_ns,
            InFlightKind::ConnectComplete,
        );
        Ok((client_fd, false))
    }

    /// Poll/finalize a nonblocking stream connect started with [`SimNet::connect_nonblocking`].
    ///
    /// Returns `Ok(())` once connected, [`SimIoKind::WouldBlock`] while still in flight, or the
    /// terminal connect error (such as [`SimIoKind::ConnectionRefused`] or
    /// [`SimIoKind::ConnectionReset`]).
    pub fn connect_finish(&mut self, fd: i32, now_ns: u64) -> SimResult<()> {
        self.deliver_due(now_ns);
        let idx = self.require_slot(fd)?;
        let sock = self.sockets[idx].as_mut().ok_or_else(|| badf(fd))?;
        let SockRole::Connected(conn) = &mut sock.role else {
            return Err(SimIoError::new(
                SimIoKind::InvalidInput,
                "connect_finish on non-stream socket",
            ));
        };
        if conn.reset {
            return Err(SimIoError::new(
                SimIoKind::ConnectionReset,
                "connect_finish",
            ));
        }
        if conn.connect_pending {
            return Err(SimIoError::new(
                SimIoKind::WouldBlock,
                "connect in progress",
            ));
        }
        if let Some(err_kind) = conn.connect_err.take() {
            return Err(SimIoError::new(err_kind, "connect_finish"));
        }
        Ok(())
    }

    /// Create an immediately connected full-duplex pair of local stream sockets.
    pub fn socketpair(&mut self, nonblocking: bool) -> (i32, i32) {
        let pair_id = self.next_local_id;
        self.next_local_id += 1;
        let addr_a = SimAddr::Local(format!("pair#{pair_id}:0"));
        let addr_b = SimAddr::Local(format!("pair#{pair_id}:1"));

        let conn_a = ConnState::new(addr_a.clone(), addr_b.clone(), None, 0, false);
        let (fd_a, gen_a) = self.alloc_slot(SockRole::Connected(conn_a), nonblocking);
        let peer_a = SimPeer {
            fd: fd_a,
            gen: gen_a,
        };

        let conn_b = ConnState::new(addr_b, addr_a, Some(peer_a), 0, false);
        let (fd_b, gen_b) = self.alloc_slot(SockRole::Connected(conn_b), nonblocking);
        let peer_b = SimPeer {
            fd: fd_b,
            gen: gen_b,
        };

        if let Some(idx_a) = self.slot_idx(fd_a) {
            if let Some(SimSocket {
                role: SockRole::Connected(conn),
                ..
            }) = self.sockets[idx_a].as_mut()
            {
                conn.peer = Some(peer_b);
            }
        }
        (fd_a, fd_b)
    }

    /// Toggle nonblocking mode on socket `fd`.
    pub fn set_nonblocking(&mut self, fd: i32, nonblocking: bool) -> SimResult<()> {
        let idx = self.require_slot(fd)?;
        let sock = self.sockets[idx].as_mut().ok_or_else(|| badf(fd))?;
        sock.nonblocking = nonblocking;
        Ok(())
    }

    /// Returns whether socket `fd` is configured nonblocking (`false` for invalid/closed fds).
    #[must_use]
    pub fn is_nonblocking(&self, fd: i32) -> bool {
        self.slot_idx(fd)
            .and_then(|idx| self.sockets[idx].as_ref())
            .is_some_and(|s| s.nonblocking)
    }

    /// Local bound address of `fd`.
    pub fn local_addr(&self, fd: i32) -> SimResult<SimAddr> {
        let idx = self.require_slot(fd)?;
        let sock = self.sockets[idx].as_ref().ok_or_else(|| badf(fd))?;
        Ok(match &sock.role {
            SockRole::Listening(state) => state.addr.clone(),
            SockRole::Connected(conn) => conn.local_addr.clone(),
            SockRole::Datagram(dgram) => dgram.local_addr.clone(),
        })
    }

    /// Connected peer address of `fd`, or [`SimIoKind::NotConnected`] if not connected.
    pub fn peer_addr(&self, fd: i32) -> SimResult<SimAddr> {
        let idx = self.require_slot(fd)?;
        let sock = self.sockets[idx].as_ref().ok_or_else(|| badf(fd))?;
        match &sock.role {
            SockRole::Connected(conn) => {
                if conn.connect_pending || conn.connect_err.is_some() {
                    Err(SimIoError::new(SimIoKind::NotConnected, "peer_addr"))
                } else {
                    Ok(conn.peer_addr.clone())
                }
            }
            SockRole::Datagram(dgram) => dgram
                .peer
                .clone()
                .ok_or_else(|| SimIoError::new(SimIoKind::NotConnected, "peer_addr")),
            SockRole::Listening(_) => Err(SimIoError::new(SimIoKind::NotConnected, "peer_addr")),
        }
    }

    /// Send bytes on a connected stream socket (or a connected datagram socket).
    ///
    /// Preserves strict TCP FIFO delivery order via per-connection `last_tx_deliver_ns` even
    /// under `base_delay_ns` + `max_jitter_ns`, and honors `short_io`, `eagain_one_in`,
    /// `reset_one_in`, `shutdown_write` (`BrokenPipe`), and partitions (stalling stream bytes in
    /// order until healed rather than dropping bytes mid-stream). `drop_one_in` applies only when
    /// delegating to a connected datagram socket.
    pub fn send(
        &mut self,
        fd: i32,
        bytes: &[u8],
        now_ns: u64,
        choices: &mut impl ChoiceSource,
    ) -> SimResult<usize> {
        self.deliver_due(now_ns);
        let idx = self.require_slot(fd)?;
        let (is_dgram, dgram_peer, nonblocking) = {
            let sock = self.sockets[idx].as_ref().ok_or_else(|| badf(fd))?;
            match &sock.role {
                SockRole::Datagram(d) => (true, d.peer.clone(), sock.nonblocking),
                SockRole::Connected(_) => (false, None, sock.nonblocking),
                SockRole::Listening(_) => {
                    return Err(SimIoError::new(
                        SimIoKind::InvalidInput,
                        "send on listening socket",
                    ));
                }
            }
        };

        if is_dgram {
            let Some(peer) = dgram_peer else {
                return Err(SimIoError::new(
                    SimIoKind::NotConnected,
                    "send on unconnected datagram socket",
                ));
            };
            return self.send_to(fd, peer, bytes, now_ns, choices);
        }

        let dec = draw_send_decision(self.faults, bytes.len(), nonblocking, false, choices);
        let mut reset_emit: Option<ResetEmit> = None;

        struct StreamTxPlan {
            dst_fd: i32,
            dst_gen: u64,
            src_addr: SimAddr,
            dst_addr: SimAddr,
            deliver_at: u64,
            moved: usize,
        }

        let plan: Option<StreamTxPlan> = {
            let sock = self.sockets[idx].as_mut().ok_or_else(|| badf(fd))?;
            let SockRole::Connected(conn) = &mut sock.role else {
                return Err(SimIoError::new(SimIoKind::InvalidInput, "send"));
            };

            if conn.reset || dec.inject_reset {
                if !conn.reset {
                    conn.reset = true;
                    reset_emit = make_reset_emit(conn, now_ns, dec.delay_ns, false);
                    sock.rx_edge_rev += 1;
                    sock.tx_edge_rev += 1;
                }
                None
            } else if conn.connect_pending {
                return Err(SimIoError::new(
                    SimIoKind::WouldBlock,
                    "connect in progress",
                ));
            } else if let Some(err_kind) = conn.connect_err {
                return Err(SimIoError::new(err_kind, "send"));
            } else if conn.write_shut || conn.peer.is_none() {
                return Err(SimIoError::new(SimIoKind::BrokenPipe, "send"));
            } else if dec.inject_eagain && nonblocking {
                return Err(SimIoError::new(SimIoKind::WouldBlock, "send"));
            } else if bytes.is_empty() {
                return Ok(0);
            } else {
                let take = if dec.short_limit > 0 && dec.short_limit < bytes.len() {
                    dec.short_limit
                } else {
                    bytes.len()
                };
                let peer = conn
                    .peer
                    .ok_or_else(|| SimIoError::new(SimIoKind::BrokenPipe, "send"))?;
                let base_at = now_ns.saturating_add(dec.delay_ns);
                let deliver_at = base_at.max(conn.last_tx_deliver_ns);
                conn.last_tx_deliver_ns = deliver_at;
                Some(StreamTxPlan {
                    dst_fd: peer.fd,
                    dst_gen: peer.gen,
                    src_addr: conn.local_addr.clone(),
                    dst_addr: conn.peer_addr.clone(),
                    deliver_at,
                    moved: take,
                })
            }
        };

        let Some(plan) = plan else {
            if let Some(re) = reset_emit {
                self.emit_reset(re, now_ns);
            }
            return Err(SimIoError::new(SimIoKind::ConnectionReset, "send"));
        };

        let partitioned = self.is_partitioned(&plan.src_addr, &plan.dst_addr);
        if !partitioned
            && plan.deliver_at <= now_ns
            && (self.in_flight.is_empty() || !self.has_in_flight_for(plan.dst_fd, plan.dst_gen))
        {
            self.next_seq += 1;
            self.deliver_stream_data_now(plan.dst_fd, plan.dst_gen, &bytes[..plan.moved]);
        } else {
            self.enqueue_or_deliver(
                plan.dst_fd,
                plan.dst_gen,
                plan.src_addr,
                plan.dst_addr,
                plan.deliver_at,
                now_ns,
                InFlightKind::Data(bytes[..plan.moved].to_vec()),
            );
        }
        Ok(plan.moved)
    }

    /// Receive up to `max_len` bytes from a connected stream socket (or connected datagram).
    ///
    /// Returns an empty `Vec` on clean peer EOF, [`SimIoKind::WouldBlock`] when open and empty
    /// (or on injected `eagain_one_in`), and [`SimIoKind::ConnectionReset`] when reset.
    pub fn recv(
        &mut self,
        fd: i32,
        max_len: usize,
        now_ns: u64,
        choices: &mut impl ChoiceSource,
    ) -> SimResult<Vec<u8>> {
        self.deliver_due(now_ns);
        let idx = self.require_slot(fd)?;
        let (is_dgram, has_dgram_peer, avail, nonblocking) = {
            let sock = self.sockets[idx].as_ref().ok_or_else(|| badf(fd))?;
            match &sock.role {
                SockRole::Datagram(d) => (true, d.peer.is_some(), 0, sock.nonblocking),
                SockRole::Connected(c) => (false, false, c.rx_available(), sock.nonblocking),
                SockRole::Listening(_) => {
                    return Err(SimIoError::new(
                        SimIoKind::InvalidInput,
                        "recv on listening socket",
                    ));
                }
            }
        };

        if is_dgram {
            if !has_dgram_peer {
                return Err(SimIoError::new(
                    SimIoKind::NotConnected,
                    "recv on unconnected datagram socket",
                ));
            }
            let (_, payload) = self.recv_from(fd, max_len, now_ns, choices)?;
            return Ok(payload);
        }

        let bound = avail.min(max_len);
        let dec = draw_recv_decision(self.faults, bound, avail > 0, nonblocking, true, choices);
        let mut reset_emit: Option<ResetEmit> = None;

        let result: SimResult<Vec<u8>> = {
            let sock = self.sockets[idx].as_mut().ok_or_else(|| badf(fd))?;
            let SockRole::Connected(conn) = &mut sock.role else {
                return Err(SimIoError::new(SimIoKind::InvalidInput, "recv"));
            };

            if conn.reset || dec.inject_reset {
                if !conn.reset {
                    conn.reset = true;
                    reset_emit = make_reset_emit(conn, now_ns, 0, false);
                    sock.rx_edge_rev += 1;
                    sock.tx_edge_rev += 1;
                }
                Err(SimIoError::new(SimIoKind::ConnectionReset, "recv"))
            } else if conn.connect_pending {
                Err(SimIoError::new(
                    SimIoKind::WouldBlock,
                    "connect in progress",
                ))
            } else if let Some(err_kind) = conn.connect_err {
                Err(SimIoError::new(err_kind, "recv"))
            } else if max_len == 0 {
                Ok(Vec::new())
            } else if avail == 0 {
                if conn.peer_eof {
                    Ok(Vec::new())
                } else {
                    Err(SimIoError::new(SimIoKind::WouldBlock, "recv"))
                }
            } else if dec.inject_eagain && nonblocking {
                Err(SimIoError::new(SimIoKind::WouldBlock, "recv"))
            } else {
                let mut want = bound;
                if dec.short_limit > 0 && dec.short_limit < want {
                    want = dec.short_limit;
                }
                Ok(conn.take_rx(want))
            }
        };

        if let Some(re) = reset_emit {
            self.emit_reset(re, now_ns);
        }
        result
    }

    /// Number of bytes immediately readable on `fd` (or pending peer count on a listener, or
    /// length of the next queued datagram on a datagram socket).
    pub fn readable_bytes(&mut self, fd: i32, now_ns: u64) -> SimResult<usize> {
        self.deliver_due(now_ns);
        let idx = self.require_slot(fd)?;
        let sock = self.sockets[idx].as_ref().ok_or_else(|| badf(fd))?;
        Ok(match &sock.role {
            SockRole::Connected(conn) => conn.rx_available(),
            SockRole::Listening(state) => state.pending.len(),
            SockRole::Datagram(dgram) => dgram.rx_queue.front().map_or(0, |pkt| pkt.bytes.len()),
        })
    }

    /// Half-close the write side of a connected stream socket, queueing an ordered `Eof` to the
    /// peer. Further local writes return [`SimIoKind::BrokenPipe`].
    pub fn shutdown_write(
        &mut self,
        fd: i32,
        now_ns: u64,
        choices: &mut impl ChoiceSource,
    ) -> SimResult<()> {
        self.deliver_due(now_ns);
        let idx = self.require_slot(fd)?;
        if !matches!(
            self.sockets[idx].as_ref().map(|s| &s.role),
            Some(SockRole::Connected(_))
        ) {
            return Err(SimIoError::new(
                SimIoKind::InvalidInput,
                "shutdown_write on non-stream socket",
            ));
        }

        let delay_ns = draw_delay(self.faults, choices);
        let eof_emit = {
            let sock = self.sockets[idx].as_mut().ok_or_else(|| badf(fd))?;
            let SockRole::Connected(conn) = &mut sock.role else {
                return Err(SimIoError::new(SimIoKind::InvalidInput, "shutdown_write"));
            };
            if conn.write_shut {
                None
            } else {
                conn.write_shut = true;
                sock.tx_edge_rev += 1;
                conn.peer.map(|p| {
                    let deliver_at = now_ns.saturating_add(delay_ns).max(conn.last_tx_deliver_ns);
                    conn.last_tx_deliver_ns = deliver_at;
                    (
                        p,
                        conn.local_addr.clone(),
                        conn.peer_addr.clone(),
                        deliver_at,
                    )
                })
            }
        };

        if let Some((peer, src_addr, dst_addr, deliver_at)) = eof_emit {
            self.enqueue_or_deliver(
                peer.fd,
                peer.gen,
                src_addr,
                dst_addr,
                deliver_at,
                now_ns,
                InFlightKind::Eof,
            );
        }
        Ok(())
    }

    /// Forcefully reset socket `fd` and propagate an immediate `Reset` to its peer unless
    /// partitioned.
    pub fn reset_socket(&mut self, fd: i32) -> SimResult<()> {
        let idx = self.require_slot(fd)?;
        let reset_emit = {
            let sock = self.sockets[idx].as_mut().ok_or_else(|| badf(fd))?;
            match &mut sock.role {
                SockRole::Connected(conn) => {
                    if !conn.reset {
                        conn.reset = true;
                        sock.rx_edge_rev += 1;
                        sock.tx_edge_rev += 1;
                        make_reset_emit(conn, 0, 0, true)
                    } else {
                        None
                    }
                }
                SockRole::Listening(_) | SockRole::Datagram(_) => None,
            }
        };
        if let Some(re) = reset_emit {
            self.emit_reset(re, 0);
        }
        Ok(())
    }

    /// Close socket `fd`, propagating clean EOF (or resetting pending listener peers), freeing
    /// the slot with a generation bump, and cleaning stale in-flight chunks and poll entries.
    pub fn close(&mut self, fd: i32, now_ns: u64) -> SimResult<()> {
        self.deliver_due(now_ns);
        let idx = self.require_slot(fd)?;
        let sock = self.sockets[idx].take().ok_or_else(|| badf(fd))?;
        self.untrack_closed_fd(fd, sock.gen);

        match sock.role {
            SockRole::Datagram(_) => {}
            SockRole::Listening(state) => {
                for pending_peer in state.pending {
                    if !self.slot_matches(pending_peer.fd, pending_peer.gen) {
                        continue;
                    }
                    let Some(pidx) = self.slot_idx(pending_peer.fd) else {
                        continue;
                    };
                    if let Some(ps) = self.sockets[pidx].take() {
                        self.untrack_closed_fd(pending_peer.fd, ps.gen);
                        if let SockRole::Connected(conn) = ps.role {
                            if let Some(client_peer) = conn.peer {
                                self.detach_peer(client_peer, pending_peer, true);
                            }
                        }
                    }
                }
            }
            SockRole::Connected(conn) => {
                if let Some(peer) = conn.peer {
                    let self_peer = SimPeer { fd, gen: sock.gen };
                    self.detach_peer(peer, self_peer, false);
                    if !conn.write_shut && !conn.reset {
                        let deliver_at = conn.last_tx_deliver_ns.max(now_ns);
                        self.enqueue_or_deliver(
                            peer.fd,
                            peer.gen,
                            conn.local_addr,
                            conn.peer_addr,
                            deliver_at,
                            now_ns,
                            InFlightKind::Eof,
                        );
                    }
                }
            }
        }
        Ok(())
    }

    // -------------------------------------------------------------------------
    // Datagram Socket Lifecycle
    // -------------------------------------------------------------------------

    /// Bind a datagram socket at `addr` (`port == 0` or empty local name allocates an ephemeral
    /// endpoint). Duplicate active binds return [`SimIoKind::AddrInUse`].
    pub fn bind_dgram(&mut self, addr: SimAddr) -> SimResult<i32> {
        let bound_addr = match addr {
            SimAddr::V4 { addr: ip, port } => {
                let bound_port =
                    self.bind_or_alloc_port(EphemeralKind::UdpV4 { addr: ip }, port)?;
                SimAddr::V4 {
                    addr: ip,
                    port: bound_port,
                }
            }
            SimAddr::V6 { addr: ip, port } => {
                let bound_port =
                    self.bind_or_alloc_port(EphemeralKind::UdpV6 { addr: ip }, port)?;
                SimAddr::V6 {
                    addr: ip,
                    port: bound_port,
                }
            }
            SimAddr::Local(name) => {
                let bound_name = if name.is_empty() {
                    self.alloc_local_name("local-dgram")
                } else {
                    if self.local_dgram_in_use(&name) {
                        return Err(SimIoError::new(
                            SimIoKind::AddrInUse,
                            format!("bind_dgram local:{name}"),
                        ));
                    }
                    name
                };
                SimAddr::Local(bound_name)
            }
        };
        let role = SockRole::Datagram(DgramState {
            local_addr: bound_addr,
            peer: None,
            rx_queue: VecDeque::new(),
        });
        let (fd, _) = self.alloc_slot(role, false);
        Ok(fd)
    }

    /// Associate a default peer address with datagram socket `fd`, filtering queued and future
    /// incoming datagrams to that peer.
    pub fn connect_dgram(&mut self, fd: i32, addr: SimAddr) -> SimResult<()> {
        let idx = self.require_slot(fd)?;
        let sock = self.sockets[idx].as_mut().ok_or_else(|| badf(fd))?;
        let SockRole::Datagram(dgram) = &mut sock.role else {
            return Err(SimIoError::new(
                SimIoKind::InvalidInput,
                "connect_dgram on non-datagram socket",
            ));
        };
        if !dgram.local_addr.same_family(&addr) {
            return Err(SimIoError::new(
                SimIoKind::InvalidInput,
                "address family mismatch in connect_dgram",
            ));
        }

        let old_queue = std::mem::take(&mut dgram.rx_queue);
        for mut pkt in old_queue {
            if let Some(resolved_src) = dgram_deliver_src(Some(&addr), &pkt.src, pkt.from_wildcard)
            {
                pkt.src = resolved_src;
                dgram.rx_queue.push_back(pkt);
            }
        }
        dgram.peer = Some(addr);
        Ok(())
    }

    /// Send a datagram atomically from `fd` to `addr`, honoring partitions, `drop_one_in`,
    /// `base_delay_ns` + `max_jitter_ns`, `reorder_one_in`, `eagain_one_in`, and `reset_one_in`.
    /// Never applies `short_io` truncation to datagram sends.
    pub fn send_to(
        &mut self,
        fd: i32,
        addr: SimAddr,
        bytes: &[u8],
        now_ns: u64,
        choices: &mut impl ChoiceSource,
    ) -> SimResult<usize> {
        self.deliver_due(now_ns);
        let max_payload = match addr {
            SimAddr::V4 { .. } => MAX_UDP_V4_PAYLOAD,
            SimAddr::V6 { .. } => MAX_UDP_V6_PAYLOAD,
            SimAddr::Local(_) => MAX_LOCAL_DGRAM_PAYLOAD,
        };
        if bytes.len() > max_payload {
            return Err(SimIoError::new(
                SimIoKind::InvalidInput,
                "datagram exceeds maximum payload size (EMSGSIZE)",
            ));
        }

        let idx = self.require_slot(fd)?;
        let (local_addr, nonblocking) = {
            let sock = self.sockets[idx].as_ref().ok_or_else(|| badf(fd))?;
            let SockRole::Datagram(dgram) = &sock.role else {
                return Err(SimIoError::new(
                    SimIoKind::InvalidInput,
                    "send_to on non-datagram socket",
                ));
            };
            if !dgram.local_addr.same_family(&addr) {
                return Err(SimIoError::new(
                    SimIoKind::InvalidInput,
                    "address family mismatch in send_to",
                ));
            }
            (dgram.local_addr.clone(), sock.nonblocking)
        };

        let dec = draw_send_decision(self.faults, bytes.len(), nonblocking, true, choices);
        if dec.inject_reset {
            return Err(SimIoError::new(SimIoKind::ConnectionReset, "send_to"));
        }
        if dec.inject_eagain && nonblocking {
            return Err(SimIoError::new(SimIoKind::WouldBlock, "send_to"));
        }

        let sent_len = bytes.len();

        let (src_addr, from_wildcard) = resolve_dgram_source(&local_addr, &addr);
        let drop_wire = dec.drop_chunk || self.is_partitioned(&src_addr, &addr);
        if !drop_wire {
            if let Some((dst_fd, dst_gen)) = self.find_dgram_target(&addr) {
                let (extra_delay, reorder_on_deliver) = if dec.reorder {
                    if dec.delay_ns > 0 && self.faults.reorder_one_in != 1 {
                        (dec.delay_ns.max(1), false)
                    } else {
                        (0, true)
                    }
                } else {
                    (0, false)
                };
                let deliver_at = now_ns
                    .saturating_add(dec.delay_ns)
                    .saturating_add(extra_delay);
                self.enqueue_or_deliver(
                    dst_fd,
                    dst_gen,
                    src_addr.clone(),
                    addr,
                    deliver_at,
                    now_ns,
                    InFlightKind::Datagram {
                        src: src_addr,
                        from_wildcard,
                        bytes: bytes.to_vec(),
                        reorder_on_deliver,
                    },
                );
            }
        }
        Ok(sent_len)
    }

    /// Receive the next queued datagram on `fd`, truncating payloads longer than `max_len` and
    /// setting [`DatagramInfo::truncated`] to `true` when truncated.
    pub fn recv_from(
        &mut self,
        fd: i32,
        max_len: usize,
        now_ns: u64,
        choices: &mut impl ChoiceSource,
    ) -> SimResult<(DatagramInfo, Vec<u8>)> {
        self.deliver_due(now_ns);
        let idx = self.require_slot(fd)?;
        let (qlen, front_len, nonblocking) = {
            let sock = self.sockets[idx].as_ref().ok_or_else(|| badf(fd))?;
            let SockRole::Datagram(dgram) = &sock.role else {
                return Err(SimIoError::new(
                    SimIoKind::InvalidInput,
                    "recv_from on non-datagram socket",
                ));
            };
            (
                dgram.rx_queue.len(),
                dgram.rx_queue.front().map_or(0, |p| p.bytes.len()),
                sock.nonblocking,
            )
        };

        let bound = front_len.min(max_len);
        let dec = draw_recv_decision(self.faults, bound, qlen > 0, nonblocking, false, choices);
        if dec.inject_reset {
            return Err(SimIoError::new(SimIoKind::ConnectionReset, "recv_from"));
        }
        if qlen == 0 || (dec.inject_eagain && nonblocking) {
            return Err(SimIoError::new(SimIoKind::WouldBlock, "recv_from"));
        }

        let sock = self.sockets[idx].as_mut().ok_or_else(|| badf(fd))?;
        let SockRole::Datagram(dgram) = &mut sock.role else {
            return Err(SimIoError::new(SimIoKind::InvalidInput, "recv_from"));
        };
        let pkt = dgram
            .rx_queue
            .pop_front()
            .ok_or_else(|| SimIoError::new(SimIoKind::WouldBlock, "recv_from"))?;

        let orig_len = pkt.bytes.len();
        let read = orig_len.min(max_len);
        let truncated = read < orig_len;
        let out = pkt.bytes[..read].to_vec();
        Ok((
            DatagramInfo {
                src: pkt.src,
                truncated,
            },
            out,
        ))
    }

    // -------------------------------------------------------------------------
    // Virtual-Clock SimPoll
    // -------------------------------------------------------------------------

    /// Allocate a new virtual-clock readiness poller and return its identifier.
    #[must_use]
    pub fn create_poller(&mut self) -> u64 {
        let pid = self.next_poller_id;
        self.next_poller_id += 1;
        self.pollers.insert(pid, PollerState::default());
        pid
    }

    /// Close poller `poller_id`, releasing all of its registrations and edge marks.
    pub fn close_poller(&mut self, poller_id: u64) {
        self.pollers.remove(&poller_id);
    }

    /// Register live socket `fd` on `poller_id` with `interest`.
    pub fn poll_register(&mut self, poller_id: u64, fd: i32, interest: Interest) -> SimResult<()> {
        if !self.pollers.contains_key(&poller_id) {
            return Err(SimIoError::new(
                SimIoKind::InvalidInput,
                "unknown or closed poller",
            ));
        }
        if fd < 0 {
            return Err(badf(fd));
        }
        if interest.is_empty() {
            return Err(SimIoError::new(
                SimIoKind::InvalidInput,
                "poll interest must request readable and/or writable",
            ));
        }
        let live_gen = self.slot_gen(fd).ok_or_else(|| badf(fd))?;
        let poller = self
            .pollers
            .get_mut(&poller_id)
            .ok_or_else(|| SimIoError::new(SimIoKind::InvalidInput, "unknown or closed poller"))?;
        if let Some(existing) = poller.regs.get(&fd) {
            if existing.gen == live_gen {
                return Err(SimIoError::new(
                    SimIoKind::AlreadyExists,
                    format!("fd {fd} already registered"),
                ));
            }
        }
        poller.regs.insert(
            fd,
            PollEntry {
                gen: live_gen,
                interest,
                last_edge: None,
            },
        );
        Ok(())
    }

    /// Modify `interest` for an active registration of `fd` on `poller_id`, resetting any
    /// edge-triggered watermark.
    pub fn poll_modify(&mut self, poller_id: u64, fd: i32, interest: Interest) -> SimResult<()> {
        if !self.pollers.contains_key(&poller_id) {
            return Err(SimIoError::new(
                SimIoKind::InvalidInput,
                "unknown or closed poller",
            ));
        }
        if fd < 0 {
            return Err(badf(fd));
        }
        if interest.is_empty() {
            return Err(SimIoError::new(
                SimIoKind::InvalidInput,
                "poll interest must request readable and/or writable",
            ));
        }
        let live_gen = self.slot_gen(fd);
        let poller = self
            .pollers
            .get_mut(&poller_id)
            .ok_or_else(|| SimIoError::new(SimIoKind::InvalidInput, "unknown or closed poller"))?;
        match poller.regs.get_mut(&fd) {
            Some(entry) if Some(entry.gen) == live_gen => {
                entry.interest = interest;
                entry.last_edge = None;
                Ok(())
            }
            Some(_) => {
                poller.regs.remove(&fd);
                Err(SimIoError::new(
                    SimIoKind::NotFound,
                    format!("stale registration for fd {fd}"),
                ))
            }
            None => Err(SimIoError::new(
                SimIoKind::NotFound,
                format!("fd {fd} not registered"),
            )),
        }
    }

    /// Remove `fd` from `poller_id`.
    pub fn poll_deregister(&mut self, poller_id: u64, fd: i32) -> SimResult<()> {
        let poller = self
            .pollers
            .get_mut(&poller_id)
            .ok_or_else(|| SimIoError::new(SimIoKind::InvalidInput, "unknown or closed poller"))?;
        if poller.regs.remove(&fd).is_none() {
            return Err(SimIoError::new(
                SimIoKind::NotFound,
                format!("fd {fd} not registered"),
            ));
        }
        Ok(())
    }

    /// Poll `poller_id` using virtual monotonic `clock` without sleeping.
    ///
    /// 1. Delivers due chunks at `clock.now_ns()` and scans registered FDs in ascending `fd` order.
    /// 2. Returns immediately if any FD is ready (updating edge-triggered marks).
    /// 3. If `timeout_ns == Some(0)`, returns an empty `Vec` without advancing `clock`.
    /// 4. Otherwise jumps `clock` directly to each in-flight delivery within `deadline` until an
    ///    event becomes ready or `deadline` is reached (advancing `clock` to `deadline` on
    ///    timeout).
    pub fn poll(
        &mut self,
        poller_id: u64,
        clock: &mut SimClock,
        timeout_ns: Option<u64>,
    ) -> SimResult<Vec<PollEvent>> {
        if !self.pollers.contains_key(&poller_id) {
            return Err(SimIoError::new(
                SimIoKind::InvalidInput,
                "unknown or closed poller",
            ));
        }

        let start = clock.now_ns();
        self.deliver_due(start);
        let events = self.scan_poller(poller_id);
        if !events.is_empty() {
            return Ok(events);
        }
        if timeout_ns == Some(0) {
            return Ok(Vec::new());
        }

        let deadline = timeout_ns.map(|dt| start.saturating_add(dt));
        loop {
            let cur = clock.now_ns();
            let Some(next_ts) = self.next_delivery_ns() else {
                break;
            };
            if let Some(dl) = deadline {
                if next_ts > dl {
                    break;
                }
            }
            let before_len = self.in_flight.len();
            clock.advance_to_ns(next_ts);
            self.deliver_due(clock.now_ns());
            let events = self.scan_poller(poller_id);
            if !events.is_empty() {
                return Ok(events);
            }
            // Defensive termination guard: every loop step must either advance virtual time or
            // drain at least one in-flight chunk.
            if next_ts <= cur && self.in_flight.len() >= before_len {
                break;
            }
        }

        if let Some(dl) = deadline {
            clock.advance_to_ns(dl);
            self.deliver_due(clock.now_ns());
            let events = self.scan_poller(poller_id);
            if !events.is_empty() {
                return Ok(events);
            }
        }
        Ok(Vec::new())
    }

    // -------------------------------------------------------------------------
    // Internal Helpers
    // -------------------------------------------------------------------------

    fn slot_idx(&self, fd: i32) -> Option<usize> {
        if fd < SIMNET_FD_BASE {
            return None;
        }
        let idx = (fd - SIMNET_FD_BASE) as usize;
        if idx < self.sockets.len() {
            Some(idx)
        } else {
            None
        }
    }

    fn require_slot(&self, fd: i32) -> SimResult<usize> {
        let idx = self.slot_idx(fd).ok_or_else(|| badf(fd))?;
        if self.sockets[idx].is_some() {
            Ok(idx)
        } else {
            Err(badf(fd))
        }
    }

    fn slot_gen(&self, fd: i32) -> Option<u64> {
        self.slot_idx(fd)
            .and_then(|idx| self.sockets[idx].as_ref())
            .map(|s| s.gen)
    }

    fn slot_matches(&self, fd: i32, gen: u64) -> bool {
        self.slot_gen(fd) == Some(gen)
    }

    fn alloc_slot(&mut self, role: SockRole, nonblocking: bool) -> (i32, u64) {
        let gen = self.next_gen;
        self.next_gen += 1;
        let sock = SimSocket {
            gen,
            role,
            nonblocking,
            rx_edge_rev: 1,
            tx_edge_rev: 1,
        };
        let start = self.first_free.min(self.sockets.len());
        for i in start..self.sockets.len() {
            if self.sockets[i].is_none() {
                self.sockets[i] = Some(sock);
                self.first_free = i + 1;
                return (SIMNET_FD_BASE + i as i32, gen);
            }
        }
        let idx = self.sockets.len();
        self.sockets.push(Some(sock));
        self.first_free = idx + 1;
        (SIMNET_FD_BASE + idx as i32, gen)
    }

    fn alloc_local_name(&mut self, prefix: &str) -> String {
        let id = self.next_local_id;
        self.next_local_id += 1;
        format!("{prefix}#{id}")
    }

    fn is_partitioned_v4(
        &self,
        src_addr: u32,
        src_port: u16,
        dst_addr: u32,
        dst_port: u16,
    ) -> bool {
        self.partitions
            .iter()
            .any(|p| p.from.matches(src_addr, src_port) && p.to.matches(dst_addr, dst_port))
    }

    fn pair_partitioned_v4(&self, a_addr: u32, a_port: u16, b_addr: u32, b_port: u16) -> bool {
        self.is_partitioned_v4(a_addr, a_port, b_addr, b_port)
            || self.is_partitioned_v4(b_addr, b_port, a_addr, a_port)
    }

    fn is_partitioned_local(&self, src: &str, dst: &str) -> bool {
        self.local_partitions
            .iter()
            .any(|p| local_matches(&p.from, src) && local_matches(&p.to, dst))
    }

    fn pair_partitioned_local(&self, a: &str, b: &str) -> bool {
        self.is_partitioned_local(a, b) || self.is_partitioned_local(b, a)
    }

    fn target_in_use(&self, kind: EphemeralKind, port: u16) -> bool {
        for sock in self.sockets.iter().flatten() {
            let clash = match kind {
                EphemeralKind::TcpV4 { addr } => match &sock.role {
                    SockRole::Listening(ListenState {
                        addr: SimAddr::V4 { addr: sa, port: sp },
                        ..
                    }) => *sp == port && v4_addr_conflict(*sa, addr),
                    SockRole::Connected(ConnState {
                        local_addr: SimAddr::V4 { addr: sa, port: sp },
                        ..
                    }) => *sp == port && v4_addr_conflict(*sa, addr),
                    _ => false,
                },
                EphemeralKind::UdpV4 { addr } => matches!(
                    &sock.role,
                    SockRole::Datagram(DgramState {
                        local_addr: SimAddr::V4 { addr: sa, port: sp },
                        ..
                    }) if *sp == port && v4_addr_conflict(*sa, addr)
                ),
                EphemeralKind::TcpV6 { addr } => match &sock.role {
                    SockRole::Listening(ListenState {
                        addr: SimAddr::V6 { addr: sa, port: sp },
                        ..
                    }) => *sp == port && v6_addr_conflict(*sa, addr),
                    SockRole::Connected(ConnState {
                        local_addr: SimAddr::V6 { addr: sa, port: sp },
                        ..
                    }) => *sp == port && v6_addr_conflict(*sa, addr),
                    _ => false,
                },
                EphemeralKind::UdpV6 { addr } => matches!(
                    &sock.role,
                    SockRole::Datagram(DgramState {
                        local_addr: SimAddr::V6 { addr: sa, port: sp },
                        ..
                    }) if *sp == port && v6_addr_conflict(*sa, addr)
                ),
            };
            if clash {
                return true;
            }
        }
        false
    }

    fn alloc_ephemeral(&mut self, kind: EphemeralKind) -> SimResult<u16> {
        let span = 65_536usize - usize::from(SIMNET_EPHEMERAL_BASE);
        for _ in 0..span {
            let p = match kind {
                EphemeralKind::TcpV4 { .. } => self.next_ephemeral_v4,
                EphemeralKind::UdpV4 { .. } => self.next_udp_ephemeral_v4,
                EphemeralKind::TcpV6 { .. } => self.next_ephemeral_v6,
                EphemeralKind::UdpV6 { .. } => self.next_udp_ephemeral_v6,
            };
            let next = if p == u16::MAX {
                SIMNET_EPHEMERAL_BASE
            } else {
                p + 1
            };
            match kind {
                EphemeralKind::TcpV4 { .. } => self.next_ephemeral_v4 = next,
                EphemeralKind::UdpV4 { .. } => self.next_udp_ephemeral_v4 = next,
                EphemeralKind::TcpV6 { .. } => self.next_ephemeral_v6 = next,
                EphemeralKind::UdpV6 { .. } => self.next_udp_ephemeral_v6 = next,
            }
            if !self.target_in_use(kind, p) {
                return Ok(p);
            }
        }
        Err(SimIoError::new(
            SimIoKind::AddrInUse,
            "ephemeral port range exhausted",
        ))
    }

    fn bind_or_alloc_port(&mut self, kind: EphemeralKind, port: u16) -> SimResult<u16> {
        if port == 0 {
            return self.alloc_ephemeral(kind);
        }
        if self.target_in_use(kind, port) {
            return Err(SimIoError::new(
                SimIoKind::AddrInUse,
                format!("port {port} already in use"),
            ));
        }
        Ok(port)
    }

    fn local_stream_in_use(&self, name: &str) -> bool {
        self.sockets.iter().flatten().any(|s| {
            matches!(
                &s.role,
                SockRole::Listening(ListenState {
                    addr: SimAddr::Local(bound),
                    ..
                }) if bound == name
            )
        })
    }

    fn local_dgram_in_use(&self, name: &str) -> bool {
        self.sockets.iter().flatten().any(|s| {
            matches!(
                &s.role,
                SockRole::Datagram(DgramState {
                    local_addr: SimAddr::Local(bound),
                    ..
                }) if bound == name
            )
        })
    }

    fn find_listener_slot(&self, addr: &SimAddr) -> Option<usize> {
        let mut wild: Option<usize> = None;
        for (i, slot) in self.sockets.iter().enumerate() {
            let Some(sock) = slot else {
                continue;
            };
            let SockRole::Listening(state) = &sock.role else {
                continue;
            };
            match (&state.addr, addr) {
                (SimAddr::V4 { addr: sa, port: sp }, SimAddr::V4 { addr: da, port: dp })
                    if sp == dp =>
                {
                    if sa == da {
                        return Some(i);
                    }
                    if *sa == 0 && wild.is_none() {
                        wild = Some(i);
                    }
                }
                (SimAddr::V6 { addr: sa, port: sp }, SimAddr::V6 { addr: da, port: dp })
                    if sp == dp =>
                {
                    if sa == da {
                        return Some(i);
                    }
                    if *sa == UNSPECIFIED_V6 && wild.is_none() {
                        wild = Some(i);
                    }
                }
                (SimAddr::Local(sn), SimAddr::Local(dn)) if sn == dn => {
                    return Some(i);
                }
                _ => {}
            }
        }
        wild
    }

    fn listener_has_room(&self, lidx: usize) -> bool {
        matches!(
            self.sockets[lidx].as_ref().map(|s| &s.role),
            Some(SockRole::Listening(state)) if state.pending.len() < state.backlog_cap
        )
    }

    fn find_dgram_target(&self, addr: &SimAddr) -> Option<(i32, u64)> {
        let mut wild: Option<usize> = None;
        for (i, slot) in self.sockets.iter().enumerate() {
            let Some(sock) = slot else {
                continue;
            };
            let SockRole::Datagram(dgram) = &sock.role else {
                continue;
            };
            match (&dgram.local_addr, addr) {
                (SimAddr::V4 { addr: sa, port: sp }, SimAddr::V4 { addr: da, port: dp })
                    if sp == dp =>
                {
                    if sa == da {
                        return Some((SIMNET_FD_BASE + i as i32, sock.gen));
                    }
                    if *sa == 0 && wild.is_none() {
                        wild = Some(i);
                    }
                }
                (SimAddr::V6 { addr: sa, port: sp }, SimAddr::V6 { addr: da, port: dp })
                    if sp == dp =>
                {
                    if sa == da {
                        return Some((SIMNET_FD_BASE + i as i32, sock.gen));
                    }
                    if *sa == UNSPECIFIED_V6 && wild.is_none() {
                        wild = Some(i);
                    }
                }
                (SimAddr::Local(sn), SimAddr::Local(dn)) if sn == dn => {
                    return Some((SIMNET_FD_BASE + i as i32, sock.gen));
                }
                _ => {}
            }
        }
        wild.and_then(|i| {
            self.sockets[i]
                .as_ref()
                .map(|s| (SIMNET_FD_BASE + i as i32, s.gen))
        })
    }

    fn connect_with_mode(
        &mut self,
        addr: SimAddr,
        now_ns: u64,
        force_timeout: bool,
        client_nonblocking: bool,
    ) -> SimResult<i32> {
        if force_timeout {
            return Err(SimIoError::new(
                SimIoKind::TimedOut,
                format!("connect {addr}"),
            ));
        }

        let (local_addr, lidx) = match &addr {
            SimAddr::V4 {
                addr: peer_ip,
                port: peer_port,
            } => {
                let client_ip = v4_client_addr(*peer_ip);
                if self.pair_partitioned_v4(client_ip, 0, *peer_ip, *peer_port) {
                    return Err(SimIoError::new(
                        SimIoKind::TimedOut,
                        format!("connect {addr}"),
                    ));
                }
                let Some(lidx) = self.find_listener_slot(&addr) else {
                    if !self.partitions.is_empty() {
                        let saved = self.next_ephemeral_v4;
                        if let Ok(probe_port) =
                            self.alloc_ephemeral(EphemeralKind::TcpV4 { addr: client_ip })
                        {
                            if self.pair_partitioned_v4(client_ip, probe_port, *peer_ip, *peer_port)
                            {
                                return Err(SimIoError::new(
                                    SimIoKind::TimedOut,
                                    format!("connect {addr}"),
                                ));
                            }
                        }
                        self.next_ephemeral_v4 = saved;
                    }
                    return Err(SimIoError::new(
                        SimIoKind::ConnectionRefused,
                        format!("connect {addr}"),
                    ));
                };
                let client_port = self.alloc_ephemeral(EphemeralKind::TcpV4 { addr: client_ip })?;
                if self.pair_partitioned_v4(client_ip, client_port, *peer_ip, *peer_port) {
                    return Err(SimIoError::new(
                        SimIoKind::TimedOut,
                        format!("connect {addr}"),
                    ));
                }
                if !self.listener_has_room(lidx) {
                    return Err(SimIoError::new(
                        SimIoKind::ConnectionRefused,
                        format!("connect {addr} backlog full"),
                    ));
                }
                (
                    SimAddr::V4 {
                        addr: client_ip,
                        port: client_port,
                    },
                    lidx,
                )
            }
            SimAddr::V6 { addr: peer_ip, .. } => {
                let Some(lidx) = self.find_listener_slot(&addr) else {
                    return Err(SimIoError::new(
                        SimIoKind::ConnectionRefused,
                        format!("connect {addr}"),
                    ));
                };
                if !self.listener_has_room(lidx) {
                    return Err(SimIoError::new(
                        SimIoKind::ConnectionRefused,
                        format!("connect {addr} backlog full"),
                    ));
                }
                let client_ip = v6_client_addr(*peer_ip);
                let client_port = self.alloc_ephemeral(EphemeralKind::TcpV6 { addr: client_ip })?;
                (
                    SimAddr::V6 {
                        addr: client_ip,
                        port: client_port,
                    },
                    lidx,
                )
            }
            SimAddr::Local(peer_name) => {
                if self.local_wildcard_pair_partitioned(peer_name) {
                    return Err(SimIoError::new(
                        SimIoKind::TimedOut,
                        format!("connect {addr}"),
                    ));
                }
                let Some(lidx) = self.find_listener_slot(&addr) else {
                    if !self.local_partitions.is_empty() {
                        let probe_name = format!("local#{}", self.next_local_id);
                        if self.pair_partitioned_local(&probe_name, peer_name) {
                            self.next_local_id += 1;
                            return Err(SimIoError::new(
                                SimIoKind::TimedOut,
                                format!("connect {addr}"),
                            ));
                        }
                    }
                    return Err(SimIoError::new(
                        SimIoKind::ConnectionRefused,
                        format!("connect {addr}"),
                    ));
                };
                let client_name = self.alloc_local_name("local");
                if self.pair_partitioned_local(&client_name, peer_name) {
                    return Err(SimIoError::new(
                        SimIoKind::TimedOut,
                        format!("connect {addr}"),
                    ));
                }
                if !self.listener_has_room(lidx) {
                    return Err(SimIoError::new(
                        SimIoKind::ConnectionRefused,
                        format!("connect {addr} backlog full"),
                    ));
                }
                (SimAddr::Local(client_name), lidx)
            }
        };

        let client_conn = ConnState::new(local_addr.clone(), addr.clone(), None, now_ns, false);
        let (client_fd, client_gen) =
            self.alloc_slot(SockRole::Connected(client_conn), client_nonblocking);
        self.pair_with_listener(client_fd, client_gen, local_addr, addr, lidx, now_ns, false);
        Ok(client_fd)
    }

    fn local_wildcard_pair_partitioned(&self, peer_name: &str) -> bool {
        self.local_partitions.iter().any(|p| {
            (p.from.is_empty() && local_matches(&p.to, peer_name))
                || (local_matches(&p.from, peer_name) && p.to.is_empty())
        })
    }

    #[expect(
        clippy::too_many_arguments,
        reason = "mirrors explicit peer endpoints and listener slot needed to complete pairing"
    )]
    fn pair_with_listener(
        &mut self,
        client_fd: i32,
        client_gen: u64,
        client_addr: SimAddr,
        server_addr: SimAddr,
        lidx: usize,
        now_ns: u64,
        bump_client_rev: bool,
    ) {
        let server_conn = ConnState::new(
            server_addr,
            client_addr,
            Some(SimPeer {
                fd: client_fd,
                gen: client_gen,
            }),
            now_ns,
            false,
        );
        let (server_fd, server_gen) = self.alloc_slot(SockRole::Connected(server_conn), false);
        let server_peer = SimPeer {
            fd: server_fd,
            gen: server_gen,
        };

        if let Some(cidx) = self.slot_idx(client_fd) {
            if let Some(sock) = self.sockets[cidx].as_mut() {
                if sock.gen == client_gen {
                    if let SockRole::Connected(conn) = &mut sock.role {
                        conn.peer = Some(server_peer);
                        conn.connect_pending = false;
                        conn.connect_err = None;
                    }
                    if bump_client_rev {
                        sock.tx_edge_rev += 1;
                    }
                }
            }
        }

        if let Some(lsock) = self.sockets[lidx].as_mut() {
            if let SockRole::Listening(state) = &mut lsock.role {
                state.pending.push_back(server_peer);
                lsock.rx_edge_rev += 1;
            }
        }
    }

    fn finish_pending_connect(&mut self, client_fd: i32, client_gen: u64, now_ns: u64) {
        let Some(cidx) = self.slot_idx(client_fd) else {
            return;
        };
        let (local_addr, peer_addr) = match self.sockets[cidx].as_ref() {
            Some(sock) if sock.gen == client_gen => match &sock.role {
                SockRole::Connected(conn) if conn.connect_pending && !conn.reset => {
                    (conn.local_addr.clone(), conn.peer_addr.clone())
                }
                _ => return,
            },
            _ => return,
        };

        // Partition in either direction (SYN or SYN-ACK blocked) resolves to TimedOut.
        if self.is_partitioned(&local_addr, &peer_addr)
            || self.is_partitioned(&peer_addr, &local_addr)
        {
            if let Some(sock) = self.sockets[cidx].as_mut() {
                if sock.gen == client_gen {
                    if let SockRole::Connected(conn) = &mut sock.role {
                        conn.connect_pending = false;
                        conn.connect_err = Some(SimIoKind::TimedOut);
                    }
                    sock.tx_edge_rev += 1;
                }
            }
            return;
        }

        let found = self
            .find_listener_slot(&peer_addr)
            .filter(|&lidx| self.listener_has_room(lidx));
        let Some(lidx) = found else {
            if let Some(sock) = self.sockets[cidx].as_mut() {
                if sock.gen == client_gen {
                    if let SockRole::Connected(conn) = &mut sock.role {
                        conn.connect_pending = false;
                        conn.connect_err = Some(SimIoKind::ConnectionRefused);
                    }
                    sock.tx_edge_rev += 1;
                }
            }
            return;
        };

        self.pair_with_listener(
            client_fd, client_gen, local_addr, peer_addr, lidx, now_ns, true,
        );
    }

    fn has_in_flight_for(&self, dst_fd: i32, dst_gen: u64) -> bool {
        self.in_flight
            .iter()
            .any(|chunk| chunk.dst_fd == dst_fd && chunk.dst_gen == dst_gen)
    }

    #[expect(
        clippy::too_many_arguments,
        reason = "in-flight packet envelope carries destination handle, endpoints, timestamp, and payload"
    )]
    fn enqueue_or_deliver(
        &mut self,
        dst_fd: i32,
        dst_gen: u64,
        src_addr: SimAddr,
        dst_addr: SimAddr,
        deliver_at_ns: u64,
        now_ns: u64,
        kind: InFlightKind,
    ) {
        let seq = self.next_seq;
        self.next_seq += 1;
        if deliver_at_ns < self.min_deliver_at_ns {
            self.min_deliver_at_ns = deliver_at_ns;
        }
        let stalled_stream = matches!(kind, InFlightKind::Data(_) | InFlightKind::Eof)
            && self.is_partitioned(&src_addr, &dst_addr);
        self.in_flight.push(InFlightChunk {
            dst_fd,
            dst_gen,
            src_addr,
            dst_addr,
            deliver_at_ns,
            seq,
            kind,
        });
        if deliver_at_ns <= now_ns && !stalled_stream {
            self.deliver_due(now_ns);
        }
    }

    fn deliver_stream_data_now(&mut self, dst_fd: i32, dst_gen: u64, data: &[u8]) {
        if data.is_empty() {
            return;
        }
        let Some(idx) = self.slot_idx(dst_fd) else {
            return;
        };
        if let Some(sock) = self.sockets[idx].as_mut() {
            if sock.gen == dst_gen {
                if let SockRole::Connected(conn) = &mut sock.role {
                    if !conn.reset {
                        conn.rx.extend_from_slice(data);
                        sock.rx_edge_rev += 1;
                    }
                }
            }
        }
    }

    fn emit_reset(&mut self, re: ResetEmit, now_ns: u64) {
        if !self.slot_matches(re.dst_fd, re.dst_gen)
            || self.is_partitioned(&re.src_addr, &re.dst_addr)
        {
            return;
        }
        self.enqueue_or_deliver(
            re.dst_fd,
            re.dst_gen,
            re.src_addr,
            re.dst_addr,
            re.deliver_at,
            now_ns,
            InFlightKind::Reset,
        );
    }

    fn detach_peer(&mut self, peer: SimPeer, from: SimPeer, reset_peer: bool) {
        if !self.slot_matches(peer.fd, peer.gen) {
            return;
        }
        let Some(pidx) = self.slot_idx(peer.fd) else {
            return;
        };
        if let Some(sock) = self.sockets[pidx].as_mut() {
            if sock.gen == peer.gen {
                if let SockRole::Connected(conn) = &mut sock.role {
                    if conn.peer == Some(from) {
                        conn.peer = None;
                        if reset_peer {
                            conn.reset = true;
                            sock.rx_edge_rev += 1;
                            sock.tx_edge_rev += 1;
                        }
                    }
                }
            }
        }
    }

    fn untrack_closed_fd(&mut self, fd: i32, closed_gen: u64) {
        if let Some(idx) = self.slot_idx(fd) {
            if idx < self.first_free {
                self.first_free = idx;
            }
        }
        for poller in self.pollers.values_mut() {
            if let Some(entry) = poller.regs.get(&fd) {
                if entry.gen == closed_gen {
                    poller.regs.remove(&fd);
                }
            }
        }
        if !self.in_flight.is_empty() {
            let mut next_min = u64::MAX;
            self.in_flight.retain(|chunk| {
                let keep = !(chunk.dst_fd == fd && chunk.dst_gen == closed_gen);
                if keep && chunk.deliver_at_ns < next_min {
                    next_min = chunk.deliver_at_ns;
                }
                keep
            });
            self.min_deliver_at_ns = next_min;
        }
    }

    fn raw_ready(&self, fd: i32, interest: Interest) -> Option<(ReadySet, u64, u64, u64)> {
        let idx = self.slot_idx(fd)?;
        let sock = self.sockets[idx].as_ref()?;
        let mut ready = ReadySet::default();
        match &sock.role {
            SockRole::Listening(state) => {
                if interest.readable && !state.pending.is_empty() {
                    ready.readable = true;
                }
            }
            SockRole::Datagram(dgram) => {
                if interest.readable && !dgram.rx_queue.is_empty() {
                    ready.readable = true;
                }
                if interest.writable {
                    ready.writable = true;
                }
            }
            SockRole::Connected(conn) => {
                if conn.reset {
                    ready.error = true;
                    ready.hangup = true;
                    if interest.readable {
                        ready.readable = true;
                    }
                    if conn.connect_pending && interest.writable {
                        ready.writable = true;
                    }
                } else if conn.connect_pending {
                    // Handshake still in flight.
                } else if conn.connect_err.is_some() {
                    ready.error = true;
                    ready.hangup = true;
                    if interest.writable {
                        ready.writable = true;
                    }
                } else {
                    if interest.readable && (conn.rx_available() > 0 || conn.peer_eof) {
                        ready.readable = true;
                    }
                    if conn.peer_eof && conn.write_shut {
                        ready.hangup = true;
                    }
                    if interest.writable && !conn.write_shut && conn.peer.is_some() {
                        ready.writable = true;
                    }
                }
            }
        }
        Some((ready, sock.rx_edge_rev, sock.tx_edge_rev, sock.gen))
    }

    fn scan_poller(&mut self, poller_id: u64) -> Vec<PollEvent> {
        // Snapshot registrations in ascending FD order (`BTreeMap` guarantees deterministic order).
        let snapshot: Vec<(i32, PollEntry)> = match self.pollers.get(&poller_id) {
            Some(p) => p.regs.iter().map(|(&fd, &entry)| (fd, entry)).collect(),
            None => return Vec::new(),
        };

        let mut events = Vec::new();
        let mut edge_updates: Vec<(i32, EdgeMark)> = Vec::new();
        let mut stale_fds: Vec<i32> = Vec::new();

        for (fd, entry) in snapshot {
            let Some((ready, rx_edge_rev, tx_edge_rev, live_gen)) =
                self.raw_ready(fd, entry.interest)
            else {
                stale_fds.push(fd);
                continue;
            };
            if live_gen != entry.gen {
                stale_fds.push(fd);
                continue;
            }
            if !entry.interest.edge_triggered {
                if !ready.is_empty() {
                    events.push(PollEvent { fd, ready });
                }
            } else {
                let changed = match entry.last_edge {
                    None => !ready.is_empty(),
                    Some(prev) => {
                        if ready.is_empty() {
                            false
                        } else if prev.gen != live_gen || ready.has_rising_edge(prev.ready) {
                            true
                        } else {
                            let rx_arrived = (ready.readable || ready.hangup || ready.error)
                                && prev.rx_edge_rev != rx_edge_rev;
                            let tx_event = (ready.writable || ready.hangup || ready.error)
                                && prev.tx_edge_rev != tx_edge_rev;
                            rx_arrived || tx_event
                        }
                    }
                };
                edge_updates.push((
                    fd,
                    EdgeMark {
                        gen: live_gen,
                        ready,
                        rx_edge_rev,
                        tx_edge_rev,
                    },
                ));
                if changed {
                    events.push(PollEvent { fd, ready });
                }
            }
        }

        if let Some(poller) = self.pollers.get_mut(&poller_id) {
            for fd in stale_fds {
                poller.regs.remove(&fd);
            }
            for (fd, mark) in edge_updates {
                if let Some(entry) = poller.regs.get_mut(&fd) {
                    if entry.gen == mark.gen {
                        entry.last_edge = Some(mark);
                    }
                }
            }
        }
        events
    }
}

fn badf(fd: i32) -> SimIoError {
    SimIoError::new(SimIoKind::BadFd, format!("invalid socket fd {fd}"))
}

const fn v4_addr_conflict(a: u32, b: u32) -> bool {
    a == 0 || b == 0 || a == b
}

const fn v4_client_addr(addr: u32) -> u32 {
    if addr == 0 {
        SIMNET_LOOPBACK
    } else {
        addr
    }
}

fn v6_addr_conflict(a: [u8; 16], b: [u8; 16]) -> bool {
    a == UNSPECIFIED_V6 || b == UNSPECIFIED_V6 || a == b
}

fn v6_client_addr(addr: [u8; 16]) -> [u8; 16] {
    if addr == UNSPECIFIED_V6 {
        SIMNET_LOOPBACK_V6
    } else {
        addr
    }
}

fn local_matches(rule: &str, name: &str) -> bool {
    rule.is_empty() || rule == name
}

fn resolve_dgram_source(local_addr: &SimAddr, dst_addr: &SimAddr) -> (SimAddr, bool) {
    match (local_addr, dst_addr) {
        (
            SimAddr::V4 {
                addr: 0,
                port: src_port,
            },
            SimAddr::V4 { addr: dst_ip, .. },
        ) => (
            SimAddr::V4 {
                addr: v4_client_addr(*dst_ip),
                port: *src_port,
            },
            true,
        ),
        (
            SimAddr::V6 {
                addr: src_ip,
                port: src_port,
            },
            SimAddr::V6 { addr: dst_ip, .. },
        ) if *src_ip == UNSPECIFIED_V6 => (
            SimAddr::V6 {
                addr: v6_client_addr(*dst_ip),
                port: *src_port,
            },
            true,
        ),
        _ => (local_addr.clone(), false),
    }
}

fn canonical_peer_addr(peer: &SimAddr) -> SimAddr {
    match peer {
        SimAddr::V4 { addr, port } => SimAddr::V4 {
            addr: v4_client_addr(*addr),
            port: *port,
        },
        SimAddr::V6 { addr, port } => SimAddr::V6 {
            addr: v6_client_addr(*addr),
            port: *port,
        },
        SimAddr::Local(name) => SimAddr::Local(name.clone()),
    }
}

fn dgram_deliver_src(
    peer: Option<&SimAddr>,
    src: &SimAddr,
    from_wildcard: bool,
) -> Option<SimAddr> {
    let Some(p) = peer else {
        return Some(src.clone());
    };
    let expected = canonical_peer_addr(p);
    let accepted = if from_wildcard {
        src.same_family(&expected) && src.port() == expected.port()
    } else {
        *src == expected
    };
    if accepted {
        if from_wildcard {
            Some(expected)
        } else {
            Some(src.clone())
        }
    } else {
        None
    }
}

fn deliver_into_socket(sock: &mut SimSocket, kind: InFlightKind) {
    match (&mut sock.role, kind) {
        (SockRole::Connected(conn), InFlightKind::Data(bytes)) => {
            if !conn.reset && !bytes.is_empty() {
                conn.rx.extend_from_slice(&bytes);
                sock.rx_edge_rev += 1;
            }
        }
        (SockRole::Connected(conn), InFlightKind::Eof) => {
            if !conn.reset {
                conn.peer_eof = true;
                sock.rx_edge_rev += 1;
            }
        }
        (SockRole::Connected(conn), InFlightKind::Reset) => {
            if !conn.reset {
                conn.reset = true;
                sock.rx_edge_rev += 1;
                sock.tx_edge_rev += 1;
            }
        }
        (
            SockRole::Datagram(dgram),
            InFlightKind::Datagram {
                src,
                from_wildcard,
                bytes,
                reorder_on_deliver,
            },
        ) => {
            if let Some(resolved_src) = dgram_deliver_src(dgram.peer.as_ref(), &src, from_wildcard)
            {
                if reorder_on_deliver {
                    if !dgram.rx_queue.is_empty() {
                        let idx = dgram.rx_queue.len() - 1;
                        dgram.rx_queue[idx].defer_one = false;
                        dgram.rx_queue.insert(
                            idx,
                            QueuedDatagram {
                                src: resolved_src,
                                from_wildcard,
                                bytes,
                                defer_one: false,
                            },
                        );
                    } else {
                        dgram.rx_queue.push_back(QueuedDatagram {
                            src: resolved_src,
                            from_wildcard,
                            bytes,
                            defer_one: true,
                        });
                    }
                } else if dgram.rx_queue.back().is_some_and(|back| back.defer_one) {
                    let idx = dgram.rx_queue.len() - 1;
                    dgram.rx_queue[idx].defer_one = false;
                    dgram.rx_queue.insert(
                        idx,
                        QueuedDatagram {
                            src: resolved_src,
                            from_wildcard,
                            bytes,
                            defer_one: false,
                        },
                    );
                } else {
                    dgram.rx_queue.push_back(QueuedDatagram {
                        src: resolved_src,
                        from_wildcard,
                        bytes,
                        defer_one: false,
                    });
                }
                sock.rx_edge_rev += 1;
            }
        }
        _ => {}
    }
}

fn make_reset_emit(
    conn: &mut ConnState,
    now_ns: u64,
    delay_ns: u64,
    immediate: bool,
) -> Option<ResetEmit> {
    let peer = conn.peer?;
    let deliver_at = if immediate {
        0
    } else {
        let at = now_ns.saturating_add(delay_ns).max(conn.last_tx_deliver_ns);
        conn.last_tx_deliver_ns = at;
        at
    };
    Some(ResetEmit {
        dst_fd: peer.fd,
        dst_gen: peer.gen,
        src_addr: conn.local_addr.clone(),
        dst_addr: conn.peer_addr.clone(),
        deliver_at,
    })
}

/// Draws a tape-driven partial transfer cap in `1..=avail`.
/// Choice `0` always returns `avail` (healthy full transfer).
fn draw_short_cap(avail: usize, choices: &mut impl ChoiceSource) -> usize {
    if avail <= 1 {
        return avail;
    }
    match choices.pick(4) {
        0 => avail,
        1 => 1,
        2 => (avail / 2).max(1),
        _ => 1 + (choices.pick(avail as u64) as usize),
    }
}

/// Draws `base_delay_ns + uniform(0..=max_jitter_ns)`.
/// Choice `0` always produces zero jitter.
fn draw_delay(faults: NetFaults, choices: &mut impl ChoiceSource) -> u64 {
    let jitter = if faults.max_jitter_ns == 0 {
        0
    } else if faults.max_jitter_ns == u64::MAX {
        choices.uint_span(0, u64::MAX)
    } else {
        choices.pick(faults.max_jitter_ns + 1)
    };
    faults.base_delay_ns.saturating_add(jitter)
}

fn draw_send_decision(
    faults: NetFaults,
    avail: usize,
    allow_eagain: bool,
    is_datagram: bool,
    choices: &mut impl ChoiceSource,
) -> SendDecision {
    let inject_reset = choices.roll_one_in(faults.reset_one_in);
    let inject_eagain = if allow_eagain {
        choices.roll_one_in(faults.eagain_one_in)
    } else {
        false
    };
    let drop_chunk = if is_datagram {
        choices.roll_one_in(faults.drop_one_in)
    } else {
        false
    };
    let short_limit = if !is_datagram && faults.short_io && avail > 1 {
        draw_short_cap(avail, choices)
    } else {
        0
    };
    let delay_ns = draw_delay(faults, choices);
    let reorder = if is_datagram {
        choices.roll_one_in(faults.reorder_one_in)
    } else {
        false
    };
    SendDecision {
        short_limit,
        inject_eagain,
        inject_reset,
        drop_chunk,
        delay_ns,
        reorder,
    }
}

fn draw_recv_decision(
    faults: NetFaults,
    bound: usize,
    has_data: bool,
    nonblocking: bool,
    allow_short_io: bool,
    choices: &mut impl ChoiceSource,
) -> RecvDecision {
    let inject_reset = choices.roll_one_in(faults.reset_one_in);
    let inject_eagain = if nonblocking && has_data {
        choices.roll_one_in(faults.eagain_one_in)
    } else {
        false
    };
    let short_limit = if allow_short_io && faults.short_io && bound > 1 {
        draw_short_cap(bound, choices)
    } else {
        0
    };
    RecvDecision {
        short_limit,
        inject_eagain,
        inject_reset,
    }
}
