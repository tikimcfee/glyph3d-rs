//! Zero-dependency deterministic fault-injection simulation harness for `glyph3d-rs`,
//! `g3d-termd`, and `rmuxai` verification suites.
//!
//! Adapted from the MIT-licensed `anomalyco/blood` simulation standard library
//! (`std/sim/{env,fs,net}.blood`; see `NOTICE`).
//!
//! ## Intent
//! `glyph-sim` provides the deterministic virtual filesystem, socket/poll network, and virtual
//! clock behind Stage's thin real-vs-simulated I/O seams so production persistence, framing, and
//! reconnect code can be exercised against intra-512 B power-loss tears, partitions, short I/O,
//! and resets with bit-exact replay — and to keep Wave 4's `glyph-vt` rewrite and persistence
//! boundaries safe. Prefer driving real production endpoints behind thin traits over testing
//! stand-in copies.
//!
//! ## Architecture
//! - [`mod@env`]: [`ChoiceSource`] trait (choice `0` = healthy, for automatic ShortLex shrinking),
//!   built-in [`SimTape`], monotonic virtual [`SimClock`], and [`SimEnv`].
//! - [`fs`]: two-tier crash-consistent virtual filesystem ([`SimFs`]) with `fsync`/dir-fsync
//!   durability barriers, volatile ordered write barriers, file/byte-range locks, deterministic
//!   mutating-edge cuts ([`run_cut_sweep`]), and **intra-512 B subsector write tears**.
//! - [`net`]: deterministic virtual IPv4/IPv6/local stream & datagram network ([`SimNet`]) plus
//!   virtual-clock level/edge-triggered [`SimPoll`] with directional/symmetric partitions and
//!   tape-driven partial-I/O, `EAGAIN`, datagram drop/reorder, delay/jitter, and reset faults.
//! - [`SimHost`]: single-owner bundle wiring one [`SimTape`] + one [`SimClock`] across [`SimFs`],
//!   [`SimNet`], and [`SimEnv`] so entire distributed FS + network + clock scenarios replay
//!   bit-for-bit from one recorded draw sequence.
//! - [`error`]: host-independent [`SimIoError`] / [`SimIoKind`] taxonomy convertible to
//!   [`std::io::Error`].

#![forbid(unsafe_code)]

pub mod env;
pub mod error;
pub mod fs;
pub mod net;

pub use env::{mix64, ChoiceSource, SimClock, SimEnv, SimTape, TapeMode, SPLITMIX_GAMMA};
pub use error::{SimIoError, SimIoKind, SimResult};
pub use fs::{
    run_cut_sweep, CutSweepResult, DirEntry, FileKind, FlockMode, OpenHow, SimFs, SimFsFaults,
    SimStat, SyncMode, SIMFS_MAX_FILE_BYTES, SIMFS_SECTOR,
};
pub use net::{
    DatagramInfo, Endpoint, Interest, LocalPartition, NetFaults, Partition, PollEvent, ReadySet,
    SimAddr, SimNet, SimPoll, SockKind, SIMNET_EPHEMERAL_BASE, SIMNET_FD_BASE, SIMNET_LOOPBACK,
    SIMNET_LOOPBACK_V6,
};

/// Single-owner deterministic simulation host composing one shared [`SimTape`], one monotonic
/// [`SimClock`], one [`SimEnv`], one crash-consistent [`SimFs`], and one virtual [`SimNet`].
///
/// Driving all filesystem crash cuts, network faults, and virtual-clock poll steps through one
/// `SimHost` guarantees bit-exact replay from `host.draws()` via [`SimHost::replaying_strict`].
#[derive(Debug)]
pub struct SimHost {
    pub tape: SimTape,
    pub clock: SimClock,
    pub env: SimEnv,
    pub fs: SimFs,
    pub net: SimNet,
}

impl SimHost {
    /// Create a fresh exploration simulation host seeded with `seed` (clean FS/Net faults).
    #[must_use]
    pub fn seeded(seed: u64) -> Self {
        Self::with_faults(
            SimTape::fresh(seed),
            SimFsFaults::clean(),
            NetFaults::none(),
        )
    }

    /// Create a clamping-replay simulation host over recorded `draws`.
    #[must_use]
    pub fn replaying(draws: Vec<u64>) -> Self {
        Self::with_faults(
            SimTape::replaying(draws),
            SimFsFaults::clean(),
            NetFaults::none(),
        )
    }

    /// Create a strict-replay simulation host over recorded `draws`.
    #[must_use]
    pub fn replaying_strict(draws: Vec<u64>) -> Self {
        Self::with_faults(
            SimTape::replaying_strict(draws),
            SimFsFaults::clean(),
            NetFaults::none(),
        )
    }

    /// Create a strict-replay simulation host verifying both draw values and draw bounds.
    #[must_use]
    pub fn replaying_strict_with_bounds(draws: Vec<u64>, bounds: Vec<u64>) -> Self {
        Self::with_faults(
            SimTape::replaying_strict_with_bounds(draws, bounds),
            SimFsFaults::clean(),
            NetFaults::none(),
        )
    }

    /// Create a simulation host with explicit tape and initial FS/Net fault policies.
    #[must_use]
    pub fn with_faults(tape: SimTape, fs_faults: SimFsFaults, net_faults: NetFaults) -> Self {
        let mut net = SimNet::new();
        net.set_faults(net_faults);
        Self {
            tape,
            clock: SimClock::new(),
            env: SimEnv::new(),
            fs: SimFs::new(fs_faults),
            net,
        }
    }

    /// Current virtual monotonic time in nanoseconds.
    #[must_use]
    pub const fn now_ns(&self) -> u64 {
        self.clock.now_ns()
    }

    /// Synchronize [`SimFs`]'s mtime clock to [`Self::clock`] (saturating `u64 -> i64`).
    pub fn sync_fs_clock(&mut self) {
        let ns = i64::try_from(self.clock.now_ns()).unwrap_or(i64::MAX);
        self.fs.set_clock_ns(ns);
    }

    /// Advance virtual time by `delta_ns`, updating `fs`'s clock and delivering due `net` packets.
    pub fn advance_ns(&mut self, delta_ns: u64) -> u64 {
        let now = self.clock.advance_ns(delta_ns);
        self.sync_fs_clock();
        self.net.deliver_due(now);
        now
    }

    /// Advance virtual time by `delta_ms` milliseconds, updating `fs` and delivering due `net`
    /// packets.
    pub fn advance_ms(&mut self, delta_ms: u64) -> u64 {
        let now = self.clock.advance_ms(delta_ms);
        self.sync_fs_clock();
        self.net.deliver_due(now);
        now
    }

    /// Advance virtual time forward to `target_ns` (monotonic), updating `fs` and delivering due
    /// `net` packets.
    pub fn advance_to_ns(&mut self, target_ns: u64) -> u64 {
        let now = self.clock.advance_to_ns(target_ns);
        self.sync_fs_clock();
        self.net.deliver_due(now);
        now
    }

    /// Trigger a tape-driven power loss on [`Self::fs`], drawing crash cuts from [`Self::tape`].
    pub fn crash_fs(&mut self) {
        self.sync_fs_clock();
        self.fs.crash_from(&mut self.tape);
    }

    /// Accept one incoming connection using this host's clock and shared tape.
    pub fn net_accept(&mut self, listener_fd: i32, nonblocking_client: bool) -> SimResult<i32> {
        let now = self.clock.now_ns();
        self.net
            .accept(listener_fd, nonblocking_client, now, &mut self.tape)
    }

    /// Connect to `addr` using this host's clock and shared tape.
    pub fn net_connect(&mut self, addr: SimAddr) -> SimResult<i32> {
        let now = self.clock.now_ns();
        self.net.connect(addr, now, &mut self.tape)
    }

    /// Initiate a nonblocking connect to `addr` using this host's clock and shared tape.
    pub fn net_connect_nonblocking(&mut self, addr: SimAddr) -> SimResult<(i32, bool)> {
        let now = self.clock.now_ns();
        self.net.connect_nonblocking(addr, now, &mut self.tape)
    }

    /// Finish a pending nonblocking connect using this host's clock.
    pub fn net_connect_finish(&mut self, fd: i32) -> SimResult<()> {
        let now = self.clock.now_ns();
        self.net.connect_finish(fd, now)
    }

    /// Close a virtual socket using this host's clock.
    pub fn net_close(&mut self, fd: i32) -> SimResult<()> {
        let now = self.clock.now_ns();
        self.net.close(fd, now)
    }

    /// Query buffered readable bytes on a stream socket at this host's current virtual time.
    pub fn net_readable_bytes(&mut self, fd: i32) -> SimResult<usize> {
        let now = self.clock.now_ns();
        self.net.readable_bytes(fd, now)
    }

    /// Send bytes on a stream socket using this host's clock and shared tape.
    pub fn net_send(&mut self, fd: i32, bytes: &[u8]) -> SimResult<usize> {
        let now = self.clock.now_ns();
        self.net.send(fd, bytes, now, &mut self.tape)
    }

    /// Receive bytes from a stream socket using this host's clock and shared tape.
    pub fn net_recv(&mut self, fd: i32, max_len: usize) -> SimResult<Vec<u8>> {
        let now = self.clock.now_ns();
        self.net.recv(fd, max_len, now, &mut self.tape)
    }

    /// Half-close the write side of a stream socket using this host's clock and shared tape.
    pub fn net_shutdown_write(&mut self, fd: i32) -> SimResult<()> {
        let now = self.clock.now_ns();
        self.net.shutdown_write(fd, now, &mut self.tape)
    }

    /// Send a datagram using this host's clock and shared tape.
    pub fn net_send_to(&mut self, fd: i32, addr: SimAddr, bytes: &[u8]) -> SimResult<usize> {
        let now = self.clock.now_ns();
        self.net.send_to(fd, addr, bytes, now, &mut self.tape)
    }

    /// Receive a datagram using this host's clock and shared tape.
    pub fn net_recv_from(&mut self, fd: i32, max_len: usize) -> SimResult<(DatagramInfo, Vec<u8>)> {
        let now = self.clock.now_ns();
        self.net.recv_from(fd, max_len, now, &mut self.tape)
    }

    /// Poll `poller_id` against [`Self::clock`], syncing `fs`'s mtime clock if virtual time moved.
    pub fn net_poll(
        &mut self,
        poller_id: u64,
        timeout_ns: Option<u64>,
    ) -> SimResult<Vec<PollEvent>> {
        let events = self.net.poll(poller_id, &mut self.clock, timeout_ns)?;
        self.sync_fs_clock();
        Ok(events)
    }

    /// Recorded or loaded tape draw sequence.
    #[must_use]
    pub fn draws(&self) -> &[u64] {
        self.tape.draws()
    }

    /// Recorded draw bounds from exploration mode.
    #[must_use]
    pub fn bounds(&self) -> &[u64] {
        self.tape.bounds()
    }

    /// Strict replay drift diagnostic from [`Self::tape`].
    #[must_use]
    pub fn check_exact(&self) -> Option<String> {
        self.tape.check_exact()
    }

    /// Reset clock, env, fs, and net while re-seeding the tape with `seed`.
    /// Preserves both [`SimFsFaults`] and [`NetFaults`] policies so seed loops reuse one host.
    pub fn reset_seeded(&mut self, seed: u64) {
        self.tape.reset_seed(seed);
        self.clock.reset();
        self.env.reset();
        self.fs.reset();
        self.net.reset();
        self.sync_fs_clock();
    }
}
