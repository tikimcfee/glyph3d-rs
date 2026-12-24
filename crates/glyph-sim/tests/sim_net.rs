//! Integration tests for `glyph_sim::net` (`SimNet` + `SimPoll`):
//! IPv4/IPv6/Local streams & datagrams, TCP ordering under delay/jitter, `I10` 64 KiB short-I/O
//! torture, `EAGAIN` / `ECONNRESET` / `BrokenPipe` / `TimedOut` / drop / reorder faults,
//! directional & symmetric partitions, virtual-clock `SimPoll` (level & edge-triggered, slot
//! reuse generation safety), and bit-exact `SimTape` strict replay.

use glyph_sim::net::{
    DatagramInfo, Endpoint, Interest, LocalPartition, NetFaults, Partition, PollEvent, ReadySet,
    SimAddr, SimNet, SimPoll, SockKind, SIMNET_EPHEMERAL_BASE, SIMNET_FD_BASE, SIMNET_LOOPBACK,
    SIMNET_LOOPBACK_V6,
};
use glyph_sim::{ChoiceSource, SimClock, SimIoKind, SimTape};

fn send_all_nb(
    net: &mut SimNet,
    fd: i32,
    data: &[u8],
    now_ns: u64,
    tape: &mut impl ChoiceSource,
) -> (usize, usize) {
    let mut off = 0;
    let mut tries = 0;
    let mut short_writes = 0;
    while off < data.len() {
        tries += 1;
        let rem = data.len() - off;
        match net.send(fd, &data[off..], now_ns, tape) {
            Ok(n) => {
                assert!(n > 0 && n <= rem, "send returned invalid byte count {n}");
                if n < rem {
                    short_writes += 1;
                }
                off += n;
            }
            Err(e) if e.kind == SimIoKind::WouldBlock => {}
            Err(e) => panic!("unexpected send error: {e}"),
        }
    }
    (tries, short_writes)
}

fn recv_exact_nb(
    net: &mut SimNet,
    fd: i32,
    want: usize,
    now_ns: u64,
    tape: &mut impl ChoiceSource,
) -> (Vec<u8>, usize, usize) {
    let mut out = Vec::with_capacity(want);
    let mut tries = 0;
    let mut short_reads = 0;
    while out.len() < want {
        tries += 1;
        let rem = want - out.len();
        let avail_before = net.readable_bytes(fd, now_ns).unwrap();
        match net.recv(fd, rem, now_ns, tape) {
            Ok(chunk) => {
                if chunk.is_empty() {
                    break;
                }
                if chunk.len() < avail_before.min(rem) {
                    short_reads += 1;
                }
                out.extend_from_slice(&chunk);
            }
            Err(e) if e.kind == SimIoKind::WouldBlock => {}
            Err(e) => panic!("unexpected recv error: {e}"),
        }
    }
    (out, tries, short_reads)
}

#[test]
fn ipv4_ipv6_local_streams_ephemeral_ports_and_errors() {
    let mut net = SimNet::new();
    let mut tape = SimTape::fresh(1);

    // --- IPv4 stream lifecycle + deterministic ephemeral port allocation ---
    let l4 = net.listen(SimAddr::loopback_v4(0), 4).unwrap();
    assert_eq!(l4, SIMNET_FD_BASE);
    let p4 = net.local_addr(l4).unwrap().port();
    assert_eq!(p4, SIMNET_EPHEMERAL_BASE);

    // Duplicate bind (exact or wildcard on same port) fails AddrInUse.
    assert_eq!(
        net.listen(SimAddr::loopback_v4(p4), 2).unwrap_err().kind,
        SimIoKind::AddrInUse
    );
    assert_eq!(
        net.listen(SimAddr::unspecified_v4(p4), 2).unwrap_err().kind,
        SimIoKind::AddrInUse
    );

    // Unbound port fails ConnectionRefused.
    assert_eq!(
        net.connect(SimAddr::loopback_v4(8080), 0, &mut tape)
            .unwrap_err()
            .kind,
        SimIoKind::ConnectionRefused
    );

    // Empty listener accept fails WouldBlock.
    assert_eq!(
        net.accept(l4, false, 0, &mut tape).unwrap_err().kind,
        SimIoKind::WouldBlock
    );

    let c4 = net.connect(SimAddr::loopback_v4(p4), 0, &mut tape).unwrap();
    assert_eq!(
        net.local_addr(c4).unwrap().port(),
        SIMNET_EPHEMERAL_BASE + 1
    );
    assert_eq!(net.peer_addr(c4).unwrap(), SimAddr::loopback_v4(p4));
    assert_eq!(net.readable_bytes(l4, 0).unwrap(), 1);

    let s4 = net.accept(l4, true, 0, &mut tape).unwrap();
    assert!(net.is_nonblocking(s4));
    assert_eq!(net.local_addr(s4).unwrap(), SimAddr::loopback_v4(p4));
    assert_eq!(net.peer_addr(s4).unwrap(), net.local_addr(c4).unwrap());

    assert_eq!(net.send(c4, b"hello-v4", 0, &mut tape).unwrap(), 8);
    assert_eq!(net.readable_bytes(s4, 0).unwrap(), 8);
    assert_eq!(net.recv(s4, 5, 0, &mut tape).unwrap(), b"hello");
    assert_eq!(net.recv(s4, 16, 0, &mut tape).unwrap(), b"-v4");
    assert_eq!(net.send(s4, b"reply-v4", 0, &mut tape).unwrap(), 8);
    assert_eq!(net.recv(c4, 16, 0, &mut tape).unwrap(), b"reply-v4");

    // --- IPv6 isolated port space + wildcard [::] listener ---
    let l6 = net.listen(SimAddr::unspecified_v6(0), 2).unwrap();
    let p6 = net.local_addr(l6).unwrap().port();
    assert_eq!(p6, SIMNET_EPHEMERAL_BASE); // isolated from IPv4 TCP space!
    assert_eq!(
        net.listen(SimAddr::loopback_v6(p6), 2).unwrap_err().kind,
        SimIoKind::AddrInUse
    );

    // Cross-family connect to IPv6-only port fails ConnectionRefused.
    assert_eq!(
        net.connect(SimAddr::loopback_v4(9991), 0, &mut tape)
            .unwrap_err()
            .kind,
        SimIoKind::ConnectionRefused
    );
    let l6_only = net.listen(SimAddr::loopback_v6(9991), 2).unwrap();
    assert_eq!(
        net.connect(SimAddr::loopback_v4(9991), 0, &mut tape)
            .unwrap_err()
            .kind,
        SimIoKind::ConnectionRefused
    );

    let c6 = net.connect(SimAddr::loopback_v6(p6), 0, &mut tape).unwrap();
    let s6 = net.accept(l6, false, 0, &mut tape).unwrap();
    assert_eq!(
        net.local_addr(s6).unwrap(),
        SimAddr::V6 {
            addr: SIMNET_LOOPBACK_V6,
            port: p6
        }
    );
    assert_eq!(net.send(c6, b"hello-v6", 0, &mut tape).unwrap(), 8);
    assert_eq!(net.recv(s6, 16, 0, &mut tape).unwrap(), b"hello-v6");

    // --- SimAddr::Local stream lifecycle + backlog cap ---
    let ll = net.listen(SimAddr::local("control.sock"), 1).unwrap();
    assert_eq!(
        net.listen(SimAddr::local("control.sock"), 1)
            .unwrap_err()
            .kind,
        SimIoKind::AddrInUse
    );
    assert_eq!(
        net.connect(SimAddr::local("missing.sock"), 0, &mut tape)
            .unwrap_err()
            .kind,
        SimIoKind::ConnectionRefused
    );
    let cl = net
        .connect(SimAddr::local("control.sock"), 0, &mut tape)
        .unwrap();
    // Backlog is 1, so a second unaccepted connect fails ConnectionRefused.
    assert_eq!(
        net.connect(SimAddr::local("control.sock"), 0, &mut tape)
            .unwrap_err()
            .kind,
        SimIoKind::ConnectionRefused
    );
    let sl = net.accept(ll, false, 0, &mut tape).unwrap();
    assert_eq!(net.local_addr(sl).unwrap(), SimAddr::local("control.sock"));
    assert_eq!(net.peer_addr(cl).unwrap(), SimAddr::local("control.sock"));
    assert_eq!(net.send(cl, b"ipc-frame", 0, &mut tape).unwrap(), 9);
    assert_eq!(net.recv(sl, 32, 0, &mut tape).unwrap(), b"ipc-frame");

    // --- socketpair ---
    let (pa, pb) = net.socketpair(true);
    assert!(net.is_nonblocking(pa) && net.is_nonblocking(pb));
    assert_eq!(net.peer_addr(pa).unwrap(), net.local_addr(pb).unwrap());
    assert_eq!(net.peer_addr(pb).unwrap(), net.local_addr(pa).unwrap());
    assert_eq!(net.send(pa, b"ping", 0, &mut tape).unwrap(), 4);
    assert_eq!(net.recv(pb, 16, 0, &mut tape).unwrap(), b"ping");
    assert_eq!(net.send(pb, b"pong", 0, &mut tape).unwrap(), 4);
    assert_eq!(net.recv(pa, 16, 0, &mut tape).unwrap(), b"pong");

    // Close everything and confirm zero leaks + BadFd on stale descriptor.
    for fd in [c4, s4, l4, c6, s6, l6, l6_only, cl, sl, ll, pa, pb] {
        net.close(fd, 0).unwrap();
    }
    assert_eq!(net.open_socket_count(), 0);
    assert_eq!(net.local_addr(c4).unwrap_err().kind, SimIoKind::BadFd);
    assert_eq!(net.close(c4, 0).unwrap_err().kind, SimIoKind::BadFd);
}

#[test]
fn tcp_stream_preserves_strict_order_under_delay_and_jitter() {
    let mut net = SimNet::new();
    let mut clock = SimClock::new();
    let mut tape = SimTape::fresh(0xC0FF_EE42);

    let (client, server) = net.socketpair(true);
    net.set_faults(NetFaults {
        base_delay_ns: 2_000_000,
        max_jitter_ns: 25_000_000,
        ..NetFaults::none()
    });

    let mut expected = Vec::new();
    for i in 0u32..120 {
        let chunk = format!("[{i:04}:payload-order-check]");
        expected.extend_from_slice(chunk.as_bytes());
        let wrote = net
            .send(client, chunk.as_bytes(), clock.now_ns(), &mut tape)
            .unwrap();
        assert_eq!(wrote, chunk.len());
        // Slightly advance clock between sends so jitter intervals overlap heavily.
        clock.advance_ns(500_000);
    }

    // Also append a zero-delay chunk behind delayed chunks: must stay clamped behind them!
    net.set_faults(NetFaults::none());
    let tail = b"::FINAL-TAIL::";
    expected.extend_from_slice(tail);
    assert_eq!(
        net.send(client, tail, clock.now_ns(), &mut tape).unwrap(),
        tail.len()
    );
    assert!(net.in_flight_count() > 0);

    // Drain via virtual-clock SimPoll until all bytes arrive.
    let poller = SimPoll::new(&mut net);
    poller
        .register(&mut net, server, Interest::READABLE)
        .unwrap();
    let mut got = Vec::new();
    while got.len() < expected.len() {
        let evs = poller
            .poll(&mut net, &mut clock, Some(500_000_000))
            .unwrap();
        assert!(!evs.is_empty(), "expected pending delayed stream bytes");
        assert_eq!(evs[0].fd, server);
        assert!(evs[0].ready.readable);
        let chunk = net.recv(server, 4096, clock.now_ns(), &mut tape).unwrap();
        got.extend_from_slice(&chunk);
    }

    assert_eq!(
        got, expected,
        "TCP stream bytes must never reorder under jitter"
    );
    assert_eq!(net.in_flight_count(), 0);
    poller.close(&mut net);
}

#[test]
fn short_io_i10_torture_reassembles_64kib_identically() {
    let mut net = SimNet::new();
    let mut tape = SimTape::fresh(0x1064_CAFE);

    let lfd = net.listen(SimAddr::loopback_v4(0), 4).unwrap();
    let port = net.local_addr(lfd).unwrap().port();
    let client = net
        .connect(SimAddr::loopback_v4(port), 0, &mut tape)
        .unwrap();
    let server = net.accept(lfd, true, 0, &mut tape).unwrap();
    net.set_nonblocking(client, true).unwrap();

    net.set_faults(NetFaults {
        short_io: true,
        ..NetFaults::none()
    });

    // Deterministic 64 KiB payload where every 4-byte word is unique.
    let total_bytes = 64 * 1024;
    let mut payload = Vec::with_capacity(total_bytes);
    for idx in 0u32..(total_bytes as u32 / 4) {
        let mixed = idx.wrapping_mul(2_654_435_761) ^ (idx >> 7);
        payload.extend_from_slice(&mixed.to_le_bytes());
    }
    assert_eq!(payload.len(), total_bytes);

    let mut sent = 0usize;
    let mut received = Vec::with_capacity(total_bytes);
    let mut short_sends = 0usize;
    let mut short_recvs = 0usize;
    let mut one_byte_transfers = 0usize;

    while sent < total_bytes || received.len() < total_bytes {
        if sent < total_bytes {
            let rem = total_bytes - sent;
            let step_slice = &payload[sent..(sent + rem.min(4096))];
            let n = net.send(client, step_slice, 0, &mut tape).unwrap();
            assert!(n > 0 && n <= step_slice.len());
            if n < step_slice.len() {
                short_sends += 1;
            }
            if n == 1 {
                one_byte_transfers += 1;
            }
            sent += n;
        }
        let avail = net.readable_bytes(server, 0).unwrap();
        if avail > 0 {
            let want = (total_bytes - received.len()).min(4096);
            let chunk = net.recv(server, want, 0, &mut tape).unwrap();
            assert!(!chunk.is_empty() && chunk.len() <= want);
            if chunk.len() < avail.min(want) {
                short_recvs += 1;
            }
            if chunk.len() == 1 {
                one_byte_transfers += 1;
            }
            received.extend_from_slice(&chunk);
        }
    }

    assert_eq!(
        received, payload,
        "64 KiB stream must reassemble bit-for-bit"
    );
    assert!(
        short_sends >= 10,
        "expected many short sends under short_io, saw {short_sends}"
    );
    assert!(
        short_recvs >= 10,
        "expected many short recvs under short_io, saw {short_recvs}"
    );
    assert!(
        one_byte_transfers >= 2,
        "expected 1-byte torture transfers under short_io, saw {one_byte_transfers}"
    );
}

#[test]
fn fault_injection_eagain_reset_half_close_and_connect_timeout() {
    let mut net = SimNet::new();
    let mut clock = SimClock::new();
    let mut tape = SimTape::fresh(42);

    let lfd = net.listen(SimAddr::loopback_v4(9100), 4).unwrap();
    let client = net
        .connect(SimAddr::loopback_v4(9100), clock.now_ns(), &mut tape)
        .unwrap();
    net.set_nonblocking(client, true).unwrap();

    // Inject EAGAIN on nonblocking accept until it succeeds.
    net.set_faults(NetFaults {
        eagain_one_in: 2,
        ..NetFaults::none()
    });
    let mut accept_eagains = 0usize;
    let server = loop {
        match net.accept(lfd, true, clock.now_ns(), &mut tape) {
            Ok(fd) => break fd,
            Err(e) if e.kind == SimIoKind::WouldBlock => accept_eagains += 1,
            Err(e) => panic!("unexpected accept error: {e}"),
        }
    };
    assert!(accept_eagains > 0 || net.is_nonblocking(server));

    // Blocking sockets ignore eagain_one_in = 1; nonblocking sockets always fail WouldBlock.
    net.set_faults(NetFaults {
        eagain_one_in: 1,
        ..NetFaults::none()
    });
    let (blk_a, blk_b) = net.socketpair(false);
    assert_eq!(
        net.send(blk_a, b"blk", clock.now_ns(), &mut tape).unwrap(),
        3
    );
    assert_eq!(
        net.recv(blk_b, 8, clock.now_ns(), &mut tape).unwrap(),
        b"blk"
    );
    assert_eq!(
        net.send(client, b"nb", clock.now_ns(), &mut tape)
            .unwrap_err()
            .kind,
        SimIoKind::WouldBlock
    );

    // Combined short_io + eagain_one_in on nonblocking send & recv across 16 chunks.
    net.set_faults(NetFaults {
        short_io: true,
        eagain_one_in: 2,
        ..NetFaults::none()
    });
    let msg = b"the quick brown fox jumps over the lazy dog 0123456789 repeated payload!";
    let mut total_send_tries = 0usize;
    let mut total_recv_tries = 0usize;
    for _ in 0..8 {
        let (st, _) = send_all_nb(&mut net, client, msg, clock.now_ns(), &mut tape);
        let (got, rt, _) = recv_exact_nb(&mut net, server, msg.len(), clock.now_ns(), &mut tape);
        assert_eq!(got, msg);
        total_send_tries += st;
        total_recv_tries += rt;
    }
    assert!(
        total_send_tries > 8 && total_recv_tries > 8,
        "expected retries under short_io + eagain_one_in=2: send_tries={total_send_tries}, recv_tries={total_recv_tries}"
    );

    // shutdown_write half-close: ordered behind in-flight bytes, clean EOF on peer, BrokenPipe locally,
    // while reverse direction remains open!
    net.set_faults(NetFaults {
        base_delay_ns: 10_000_000,
        ..NetFaults::none()
    });
    assert_eq!(
        net.send(client, b"last", clock.now_ns(), &mut tape)
            .unwrap(),
        4
    );
    net.shutdown_write(client, clock.now_ns(), &mut tape)
        .unwrap();
    assert_eq!(
        net.send(client, b"nope", clock.now_ns(), &mut tape)
            .unwrap_err()
            .kind,
        SimIoKind::BrokenPipe
    );

    // Before delay elapses, server sees WouldBlock (no premature EOF).
    assert_eq!(
        net.recv(server, 16, clock.now_ns(), &mut tape)
            .unwrap_err()
            .kind,
        SimIoKind::WouldBlock
    );
    clock.advance_ns(10_000_000);
    assert_eq!(
        net.recv(server, 16, clock.now_ns(), &mut tape).unwrap(),
        b"last"
    );
    assert_eq!(
        net.recv(server, 16, clock.now_ns(), &mut tape).unwrap(),
        b""
    ); // clean EOF!

    // Reverse direction (server -> client) still works!
    net.set_faults(NetFaults::none());
    assert_eq!(
        net.send(server, b"still-open", clock.now_ns(), &mut tape)
            .unwrap(),
        10
    );
    assert_eq!(
        net.recv(client, 16, clock.now_ns(), &mut tape).unwrap(),
        b"still-open"
    );

    // connect_timeout_one_in = 1 always fails TimedOut without leaking sockets.
    let open_before = net.open_socket_count();
    net.set_faults(NetFaults {
        connect_timeout_one_in: 1,
        ..NetFaults::none()
    });
    assert_eq!(
        net.connect(SimAddr::loopback_v4(9100), clock.now_ns(), &mut tape)
            .unwrap_err()
            .kind,
        SimIoKind::TimedOut
    );
    assert_eq!(net.open_socket_count(), open_before);

    // reset_one_in = 1 injects ConnectionReset and propagates Reset to peer honoring delay.
    net.set_faults(NetFaults {
        reset_one_in: 1,
        base_delay_ns: 15_000_000,
        ..NetFaults::none()
    });
    assert_eq!(
        net.send(server, b"boom", clock.now_ns(), &mut tape)
            .unwrap_err()
            .kind,
        SimIoKind::ConnectionReset
    );
    assert_eq!(net.in_flight_count(), 1);
    // Client does not see reset before delay elapses.
    net.set_faults(NetFaults::none());
    assert_eq!(
        net.recv(client, 16, clock.now_ns(), &mut tape)
            .unwrap_err()
            .kind,
        SimIoKind::WouldBlock
    );
    clock.advance_ns(15_000_000);
    assert_eq!(
        net.recv(client, 16, clock.now_ns(), &mut tape)
            .unwrap_err()
            .kind,
        SimIoKind::ConnectionReset
    );

    // Poller reports error + hangup on a reset socket.
    let p = net.create_poller();
    net.poll_register(p, client, Interest::READABLE).unwrap();
    let evs = net.poll(p, &mut clock, Some(0)).unwrap();
    assert_eq!(evs.len(), 1);
    assert!(evs[0].ready.error && evs[0].ready.hangup);
    net.close_poller(p);

    // drop_one_in = 1 NEVER drops stream bytes (TCP never drops mid-stream bytes).
    let (a, b) = net.socketpair(false);
    net.set_faults(NetFaults {
        drop_one_in: 1,
        ..NetFaults::none()
    });
    assert_eq!(
        net.send(a, b"intact", clock.now_ns(), &mut tape).unwrap(),
        6
    );
    assert_eq!(
        net.recv(b, 16, clock.now_ns(), &mut tape).unwrap(),
        b"intact"
    );
}

#[test]
fn choice_zero_tape_is_always_healthy_with_all_faults_enabled() {
    let mut net = SimNet::new();
    let mut tape = SimTape::replaying(vec![0; 256]);

    net.set_faults(NetFaults {
        short_io: true,
        eagain_one_in: 2,
        reset_one_in: 2,
        base_delay_ns: 0,
        max_jitter_ns: 50_000_000,
        drop_one_in: 2,
        connect_timeout_one_in: 2,
        reorder_one_in: 2,
    });

    // Stream path: connect, accept, full send, full recv, zero jitter!
    let lfd = net.listen(SimAddr::loopback_v4(9300), 4).unwrap();
    let cli = net
        .connect(SimAddr::loopback_v4(9300), 0, &mut tape)
        .unwrap();
    let srv = net.accept(lfd, true, 0, &mut tape).unwrap();
    net.set_nonblocking(cli, true).unwrap();

    let payload = b"choice-zero-must-move-every-single-byte-immediately";
    assert_eq!(net.send(cli, payload, 0, &mut tape).unwrap(), payload.len());
    assert_eq!(net.in_flight_count(), 0); // zero jitter!
    assert_eq!(net.recv(srv, payload.len(), 0, &mut tape).unwrap(), payload);

    // Datagram path: all datagrams arrive immediately, un-dropped, un-truncated, in strict FIFO order!
    let du_srv = net.bind_dgram(SimAddr::loopback_v4(9301)).unwrap();
    let du_cli = net.bind_dgram(SimAddr::loopback_v4(0)).unwrap();
    net.set_nonblocking(du_srv, true).unwrap();
    net.set_nonblocking(du_cli, true).unwrap();

    for i in 0u8..12 {
        let pkt = [i, i.wrapping_add(1), i.wrapping_add(2), i.wrapping_add(3)];
        assert_eq!(
            net.send_to(du_cli, SimAddr::loopback_v4(9301), &pkt, 0, &mut tape)
                .unwrap(),
            4
        );
    }
    assert_eq!(net.in_flight_count(), 0);
    for i in 0u8..12 {
        let (info, got) = net.recv_from(du_srv, 16, 0, &mut tape).unwrap();
        assert!(!info.truncated);
        assert_eq!(
            got,
            vec![i, i.wrapping_add(1), i.wrapping_add(2), i.wrapping_add(3)]
        );
    }
}

#[test]
fn directional_and_symmetric_partitions_for_endpoint_and_local_addresses() {
    let mut net = SimNet::new();
    let mut tape = SimTape::fresh(77);

    // --- IPv4 Endpoint partitions ---
    let l4 = net.listen(SimAddr::loopback_v4(9400), 4).unwrap();
    let c4 = net
        .connect(SimAddr::loopback_v4(9400), 0, &mut tape)
        .unwrap();
    let s4 = net.accept(l4, false, 0, &mut tape).unwrap();

    let c4_addr = net.local_addr(c4).unwrap();
    let s4_addr = net.local_addr(s4).unwrap();
    let ep_c = Endpoint::loopback(c4_addr.port());
    let ep_s = Endpoint::loopback(9400);

    // Directional A -> B blocked while B -> A still flows.
    net.partition(ep_c, ep_s);
    assert_eq!(net.partition_count(), 1);
    assert!(net.is_partitioned(&c4_addr, &s4_addr));
    assert!(!net.is_partitioned(&s4_addr, &c4_addr));

    assert_eq!(net.send(c4, b"blocked-", 0, &mut tape).unwrap(), 8);
    assert_eq!(net.readable_bytes(s4, 0).unwrap(), 0);
    assert_eq!(net.send(s4, b"flows", 0, &mut tape).unwrap(), 5);
    assert_eq!(net.recv(c4, 16, 0, &mut tape).unwrap(), b"flows");

    // Heal A -> B flushes stalled stream bytes in strict FIFO order ahead of new writes.
    net.heal(ep_c, ep_s);
    assert_eq!(net.partition_count(), 0);
    assert_eq!(net.send(c4, b"healed", 0, &mut tape).unwrap(), 6);
    assert_eq!(net.recv(s4, 32, 0, &mut tape).unwrap(), b"blocked-healed");

    // Symmetric partition blocks both directions and prevents new connects with TimedOut.
    net.partition_both(Endpoint::host(SIMNET_LOOPBACK), ep_s);
    assert_eq!(net.partition_count(), 2);
    assert_eq!(
        net.connect(SimAddr::loopback_v4(9400), 0, &mut tape)
            .unwrap_err()
            .kind,
        SimIoKind::TimedOut
    );
    // Closing across an active partition does NOT deliver premature EOF to the isolated peer.
    net.close(c4, 0).unwrap();
    assert_eq!(
        net.recv(s4, 16, 0, &mut tape).unwrap_err().kind,
        SimIoKind::WouldBlock
    );

    // IPv4 partition does not affect IPv6 traffic.
    let l6 = net.listen(SimAddr::loopback_v6(9400), 4).unwrap();
    let c6 = net
        .connect(SimAddr::loopback_v6(9400), 0, &mut tape)
        .unwrap();
    let s6 = net.accept(l6, false, 0, &mut tape).unwrap();
    assert_eq!(net.send(c6, b"v6-ok", 0, &mut tape).unwrap(), 5);
    assert_eq!(net.recv(s6, 16, 0, &mut tape).unwrap(), b"v6-ok");

    net.heal_both(Endpoint::host(SIMNET_LOOPBACK), ep_s);
    assert_eq!(net.partition_count(), 0);

    // --- Local address partitions ---
    let ll = net.listen(SimAddr::local("bus.sock"), 4).unwrap();
    let cl = net
        .connect(SimAddr::local("bus.sock"), 0, &mut tape)
        .unwrap();
    let sl = net.accept(ll, false, 0, &mut tape).unwrap();

    let cl_addr = net.local_addr(cl).unwrap();
    let SimAddr::Local(cl_name) = cl_addr.clone() else {
        panic!("expected local addr");
    };
    let sl_addr = SimAddr::local("bus.sock");

    // Directional local partition: cl -> bus.sock blocked, bus.sock -> cl still flows.
    net.partition_local(&cl_name, "bus.sock");
    assert!(net.is_partitioned(&cl_addr, &sl_addr));
    assert!(!net.is_partitioned(&sl_addr, &cl_addr));

    assert_eq!(net.send(cl, b"stalled-", 0, &mut tape).unwrap(), 8);
    assert_eq!(net.readable_bytes(sl, 0).unwrap(), 0);
    assert_eq!(net.send(sl, b"back-ok", 0, &mut tape).unwrap(), 7);
    assert_eq!(net.recv(cl, 16, 0, &mut tape).unwrap(), b"back-ok");

    net.heal_local(&cl_name, "bus.sock");
    assert_eq!(net.send(cl, b"now-ok", 0, &mut tape).unwrap(), 6);
    assert_eq!(net.recv(sl, 32, 0, &mut tape).unwrap(), b"stalled-now-ok");

    // Wildcard local partition blocks new connects with TimedOut until heal_all().
    net.partition_local("", "bus.sock");
    assert_eq!(
        net.connect(SimAddr::local("bus.sock"), 0, &mut tape)
            .unwrap_err()
            .kind,
        SimIoKind::TimedOut
    );
    net.heal_all();
    assert_eq!(net.partition_count(), 0);
    let cl2 = net
        .connect(SimAddr::local("bus.sock"), 0, &mut tape)
        .unwrap();
    let sl2 = net.accept(ll, false, 0, &mut tape).unwrap();
    assert_eq!(net.send(cl2, b"reconnected", 0, &mut tape).unwrap(), 11);
    assert_eq!(net.recv(sl2, 16, 0, &mut tape).unwrap(), b"reconnected");
}

#[test]
fn datagrams_framing_truncation_connect_filter_drop_and_reorder() {
    let mut net = SimNet::new();
    let mut clock = SimClock::new();
    let mut tape = SimTape::fresh(0xD6AA_1234);

    // TCP and UDP port spaces are isolated.
    let tcp_l = net.listen(SimAddr::loopback_v4(9555), 4).unwrap();
    let srv = net.bind_dgram(SimAddr::loopback_v4(9555)).unwrap();
    assert_eq!(
        net.bind_dgram(SimAddr::loopback_v4(9555)).unwrap_err().kind,
        SimIoKind::AddrInUse
    );
    let cli = net.bind_dgram(SimAddr::loopback_v4(0)).unwrap();
    let other = net.bind_dgram(SimAddr::loopback_v4(0)).unwrap();
    let cli_addr = net.local_addr(cli).unwrap();
    assert_eq!(cli_addr.port(), SIMNET_EPHEMERAL_BASE);
    assert_eq!(net.local_addr(tcp_l).unwrap().port(), 9555);

    // Message boundaries, 0-byte datagram, and truncated flag.
    assert_eq!(
        net.send_to(cli, SimAddr::loopback_v4(9555), b"one", 0, &mut tape)
            .unwrap(),
        3
    );
    assert_eq!(
        net.send_to(cli, SimAddr::loopback_v4(9555), b"", 0, &mut tape)
            .unwrap(),
        0
    );
    assert_eq!(
        net.send_to(cli, SimAddr::loopback_v4(9555), b"abcdef", 0, &mut tape)
            .unwrap(),
        6
    );

    let (info1, d1) = net.recv_from(srv, 16, 0, &mut tape).unwrap();
    assert_eq!(
        info1,
        DatagramInfo {
            src: cli_addr.clone(),
            truncated: false
        }
    );
    assert_eq!(d1, b"one");

    // 0-byte datagram marks poller readable and delivers empty payload with truncated == false.
    let p = net.create_poller();
    net.poll_register(p, srv, Interest::READABLE).unwrap();
    let evs = net.poll(p, &mut clock, Some(0)).unwrap();
    assert_eq!(evs.len(), 1);
    assert!(evs[0].ready.readable);
    let (info0, d0) = net.recv_from(srv, 0, 0, &mut tape).unwrap();
    assert_eq!(
        info0,
        DatagramInfo {
            src: cli_addr.clone(),
            truncated: false
        }
    );
    assert!(d0.is_empty());
    net.close_poller(p);

    // Oversized datagram truncates cleanly to max_len and sets truncated = true.
    let (info_trunc, d_trunc) = net.recv_from(srv, 4, 0, &mut tape).unwrap();
    assert_eq!(
        info_trunc,
        DatagramInfo {
            src: cli_addr.clone(),
            truncated: true
        }
    );
    assert_eq!(d_trunc, b"abcd");
    assert_eq!(
        net.recv_from(srv, 16, 0, &mut tape).unwrap_err().kind,
        SimIoKind::WouldBlock
    );

    // connect_dgram filters unrelated peers (both already queued and later arriving) and supports send/recv.
    let wsrv = net.bind_dgram(SimAddr::unspecified_v4(9560)).unwrap();
    assert_eq!(
        net.send_to(other, cli_addr.clone(), b"noise", 0, &mut tape)
            .unwrap(),
        5
    );
    assert_eq!(
        net.send_to(wsrv, cli_addr.clone(), b"early-wild", 0, &mut tape)
            .unwrap(),
        10
    );
    net.connect_dgram(cli, SimAddr::loopback_v4(9560)).unwrap();
    assert_eq!(net.peer_addr(cli).unwrap(), SimAddr::loopback_v4(9560));

    // Only the matching wildcard reply survived connect_dgram filtering, stamped with connected peer addr!
    let (w_info, w_data) = net.recv_from(cli, 32, 0, &mut tape).unwrap();
    assert_eq!(w_info.src, SimAddr::loopback_v4(9560));
    assert_eq!(w_data, b"early-wild");
    assert_eq!(
        net.recv_from(cli, 32, 0, &mut tape).unwrap_err().kind,
        SimIoKind::WouldBlock
    );

    // Connected send/recv works directly and drops subsequent datagrams from `other`.
    assert_eq!(net.send(cli, b"via-conn", 0, &mut tape).unwrap(), 8);
    let (_, req) = net.recv_from(wsrv, 32, 0, &mut tape).unwrap();
    assert_eq!(req, b"via-conn");
    assert_eq!(
        net.send_to(other, cli_addr.clone(), b"spoof", 0, &mut tape)
            .unwrap(),
        5
    );
    assert_eq!(
        net.recv(cli, 32, 0, &mut tape).unwrap_err().kind,
        SimIoKind::WouldBlock
    );

    // reset_one_in on recv_from surfaces ConnectionReset without consuming the queued datagram.
    assert_eq!(
        net.send_to(wsrv, cli_addr.clone(), b"keep", 0, &mut tape)
            .unwrap(),
        4
    );
    net.set_faults(NetFaults {
        reset_one_in: 1,
        ..NetFaults::none()
    });
    assert_eq!(
        net.recv_from(cli, 16, 0, &mut tape).unwrap_err().kind,
        SimIoKind::ConnectionReset
    );
    net.set_faults(NetFaults::none());
    assert_eq!(net.recv(cli, 16, 0, &mut tape).unwrap(), b"keep");

    // drop_one_in drops roughly half of datagrams while preserving intact delivery for the rest.
    let drop_srv = net.bind_dgram(SimAddr::loopback_v4(9570)).unwrap();
    let drop_cli = net.bind_dgram(SimAddr::loopback_v4(0)).unwrap();
    net.set_faults(NetFaults {
        drop_one_in: 2,
        ..NetFaults::none()
    });
    for i in 0u8..40 {
        net.send_to(drop_cli, SimAddr::loopback_v4(9570), &[i], 0, &mut tape)
            .unwrap();
    }
    net.set_faults(NetFaults::none());
    let mut arrived = Vec::new();
    while let Ok((_, pkt)) = net.recv_from(drop_srv, 8, 0, &mut tape) {
        arrived.push(pkt[0]);
    }
    assert!(
        !arrived.is_empty() && arrived.len() < 40,
        "expected partial drops under drop_one_in=2, got {} of 40",
        arrived.len()
    );

    // reorder_one_in: test BOTH zero-latency immediate reordering AND delayed reordering!
    let ro_srv = net.bind_dgram(SimAddr::loopback_v6(9580)).unwrap();
    let ro_cli = net.bind_dgram(SimAddr::loopback_v6(0)).unwrap();
    net.set_faults(NetFaults {
        reorder_one_in: 2,
        ..NetFaults::none()
    });
    let sent_seq: Vec<u8> = (0u8..24).collect();
    for &b in &sent_seq {
        net.send_to(ro_cli, SimAddr::loopback_v6(9580), &[b], 0, &mut tape)
            .unwrap();
    }
    net.set_faults(NetFaults::none());
    let mut imm_got = Vec::new();
    while let Ok((_, pkt)) = net.recv_from(ro_srv, 8, 0, &mut tape) {
        imm_got.push(pkt[0]);
    }
    assert_ne!(
        imm_got, sent_seq,
        "zero-delay reorder_one_in must reorder datagrams"
    );
    imm_got.sort_unstable();
    assert_eq!(
        imm_got, sent_seq,
        "reordering must not lose or duplicate datagrams"
    );

    // Delayed reorder_one_in with base_delay_ns > 0.
    net.set_faults(NetFaults {
        base_delay_ns: 10_000_000,
        reorder_one_in: 2,
        ..NetFaults::none()
    });
    for &b in &sent_seq {
        net.send_to(
            ro_cli,
            SimAddr::loopback_v6(9580),
            &[b],
            clock.now_ns(),
            &mut tape,
        )
        .unwrap();
    }
    net.set_faults(NetFaults::none());
    clock.advance_ns(50_000_000);
    let mut del_got = Vec::new();
    while let Ok((_, pkt)) = net.recv_from(ro_srv, 8, clock.now_ns(), &mut tape) {
        del_got.push(pkt[0]);
    }
    assert_ne!(
        del_got, sent_seq,
        "delayed reorder_one_in must reorder datagrams"
    );
    del_got.sort_unstable();
    assert_eq!(del_got, sent_seq);

    // Local datagrams + directional local partition on datagrams.
    let ld_a = net.bind_dgram(SimAddr::local("dgram-a")).unwrap();
    let ld_b = net.bind_dgram(SimAddr::local("dgram-b")).unwrap();
    assert_eq!(
        net.bind_dgram(SimAddr::local("dgram-a")).unwrap_err().kind,
        SimIoKind::AddrInUse
    );
    assert_eq!(
        net.send_to(ld_a, SimAddr::local("dgram-b"), b"local-pkt", 0, &mut tape)
            .unwrap(),
        9
    );
    let (ld_info, ld_got) = net.recv_from(ld_b, 32, 0, &mut tape).unwrap();
    assert_eq!(
        ld_info,
        DatagramInfo {
            src: SimAddr::local("dgram-a"),
            truncated: false
        }
    );
    assert_eq!(ld_got, b"local-pkt");
    net.partition_local("dgram-a", "dgram-b");
    assert_eq!(
        net.send_to(ld_a, SimAddr::local("dgram-b"), b"blocked", 0, &mut tape)
            .unwrap(),
        7
    );
    assert_eq!(
        net.recv_from(ld_b, 32, 0, &mut tape).unwrap_err().kind,
        SimIoKind::WouldBlock
    );
    assert_eq!(
        net.send_to(ld_b, SimAddr::local("dgram-a"), b"reverse-ok", 0, &mut tape)
            .unwrap(),
        10
    );
    let (_, rev_got) = net.recv_from(ld_a, 32, 0, &mut tape).unwrap();
    assert_eq!(rev_got, b"reverse-ok");
    net.heal_local("dgram-a", "dgram-b");
}

#[test]
fn simpoll_level_edge_virtual_clock_and_fd_reuse_generation_safety() {
    let mut net = SimNet::new();
    let mut clock = SimClock::new();
    let mut tape = SimTape::fresh(99);

    let lfd = net.listen(SimAddr::loopback_v4(9600), 4).unwrap();
    let p1 = net.create_poller();
    net.poll_register(p1, lfd, Interest::READABLE).unwrap();

    // Non-blocking poll (Some(0)) sees nothing and does not advance virtual time.
    assert!(net.poll(p1, &mut clock, Some(0)).unwrap().is_empty());
    assert_eq!(clock.now_ns(), 0);

    // Client connects -> listener immediately readable at t = 0.
    let client = net
        .connect(SimAddr::loopback_v4(9600), clock.now_ns(), &mut tape)
        .unwrap();
    let evs = net.poll(p1, &mut clock, Some(100_000_000)).unwrap();
    assert_eq!(
        evs,
        vec![PollEvent {
            fd: lfd,
            ready: ReadySet {
                readable: true,
                writable: false,
                hangup: false,
                error: false
            }
        }]
    );
    assert_eq!(clock.now_ns(), 0);

    let server = net.accept(lfd, true, clock.now_ns(), &mut tape).unwrap();
    net.poll_register(p1, server, Interest::READABLE).unwrap();

    // 50 ms one-way link delay:
    net.set_faults(NetFaults {
        base_delay_ns: 50_000_000,
        ..NetFaults::none()
    });
    assert_eq!(
        net.send(client, b"delayed", clock.now_ns(), &mut tape)
            .unwrap(),
        7
    );
    assert_eq!(net.readable_bytes(server, clock.now_ns()).unwrap(), 0);
    assert_eq!(net.in_flight_count(), 1);

    // Wait 20 ms -> times out cleanly at exact t = 20 ms, packet still in flight.
    assert!(net
        .poll(p1, &mut clock, Some(20_000_000))
        .unwrap()
        .is_empty());
    assert_eq!(clock.now_ns(), 20_000_000);
    assert_eq!(net.in_flight_count(), 1);

    // Wait up to 200 ms -> jumps virtual clock directly to exact t = 50 ms!
    let evs = net.poll(p1, &mut clock, Some(200_000_000)).unwrap();
    assert_eq!(clock.now_ns(), 50_000_000);
    assert_eq!(evs.len(), 1);
    assert_eq!(evs[0].fd, server);
    assert!(evs[0].ready.readable);

    // Level-triggered stays ready on repeated poll until drained.
    let evs_again = net.poll(p1, &mut clock, Some(0)).unwrap();
    assert_eq!(evs_again.len(), 1);
    assert_eq!(
        net.recv(server, 16, clock.now_ns(), &mut tape).unwrap(),
        b"delayed"
    );
    assert!(net.poll(p1, &mut clock, Some(0)).unwrap().is_empty());

    // Edge-triggered: two independent pollers do not steal each other's edge or wipe marks.
    net.set_faults(NetFaults::none());
    let p2 = net.create_poller();
    net.poll_modify(p1, server, Interest::READABLE.edge())
        .unwrap();
    net.poll_register(p2, server, Interest::READABLE.edge())
        .unwrap();

    assert_eq!(
        net.send(client, b"A", clock.now_ns(), &mut tape).unwrap(),
        1
    );
    assert_eq!(net.poll(p1, &mut clock, Some(0)).unwrap().len(), 1);
    assert!(net.poll(p1, &mut clock, Some(0)).unwrap().is_empty()); // silent until state changes
    assert_eq!(net.poll(p2, &mut clock, Some(0)).unwrap().len(), 1); // p1 did NOT steal p2's edge!
    assert!(net.poll(p2, &mut clock, Some(0)).unwrap().is_empty());

    // Deregistering from p2 does not cause a spurious re-fire on p1.
    net.poll_deregister(p2, server).unwrap();
    assert!(net.poll(p1, &mut clock, Some(0)).unwrap().is_empty());
    // New data arrival fires a fresh edge on p1.
    assert_eq!(
        net.send(client, b"B", clock.now_ns(), &mut tape).unwrap(),
        1
    );
    assert_eq!(net.poll(p1, &mut clock, Some(0)).unwrap().len(), 1);
    let _ = net.recv(server, 16, clock.now_ns(), &mut tape).unwrap();

    // --- FD slot reuse & generation check ---
    // Send delayed data to `server`, then close `server` WITHOUT deregistering from `p1`.
    net.set_faults(NetFaults {
        base_delay_ns: 40_000_000,
        ..NetFaults::none()
    });
    assert_eq!(
        net.send(client, b"stale-secret", clock.now_ns(), &mut tape)
            .unwrap(),
        12
    );
    let reused_fd = server;
    net.close(server, clock.now_ns()).unwrap();

    // Immediately open a new connection that reuses `reused_fd`!
    net.set_faults(NetFaults::none());
    let c2 = net
        .connect(SimAddr::loopback_v4(9600), clock.now_ns(), &mut tape)
        .unwrap();
    let s2 = net.accept(lfd, true, clock.now_ns(), &mut tape).unwrap();
    assert!(
        c2 == reused_fd || s2 == reused_fd,
        "expected slot reuse of fd {reused_fd}, got c2={c2} s2={s2}"
    );
    let (new_reused, new_peer) = if c2 == reused_fd { (c2, s2) } else { (s2, c2) };

    // Advance past stale packet's delivery timestamp: stale chunk MUST NOT corrupt new_reused!
    clock.advance_ns(50_000_000);
    net.deliver_due(clock.now_ns());
    assert_eq!(net.readable_bytes(new_reused, clock.now_ns()).unwrap(), 0);
    assert_eq!(
        net.recv(new_reused, 16, clock.now_ns(), &mut tape)
            .unwrap_err()
            .kind,
        SimIoKind::WouldBlock
    );

    // Register new_reused ONLY on p2, send data to it -> p1's stale reg MUST NOT fire!
    net.poll_register(p2, new_reused, Interest::READABLE)
        .unwrap();
    assert_eq!(
        net.send(new_peer, b"fresh", clock.now_ns(), &mut tape)
            .unwrap(),
        5
    );
    assert!(
        net.poll(p1, &mut clock, Some(0)).unwrap().is_empty(),
        "stale poll registration on p1 must never fire for reused fd"
    );
    let p2_evs = net.poll(p2, &mut clock, Some(0)).unwrap();
    assert_eq!(p2_evs.len(), 1);
    assert_eq!(p2_evs[0].fd, new_reused);

    // Modifying the stale fd on p1 must fail NotFound (never silently adopt new_reused).
    assert_eq!(
        net.poll_modify(p1, reused_fd, Interest::READABLE)
            .unwrap_err()
            .kind,
        SimIoKind::NotFound
    );
    // Re-registering reused_fd on p1 succeeds for the new socket, and duplicate fails AlreadyExists.
    net.poll_register(p1, reused_fd, Interest::READABLE)
        .unwrap();
    assert_eq!(
        net.poll_register(p1, reused_fd, Interest::READABLE)
            .unwrap_err()
            .kind,
        SimIoKind::AlreadyExists
    );
    assert_eq!(net.poll(p1, &mut clock, Some(0)).unwrap().len(), 1);

    // Bounded poll when all in-flight stream chunks are stalled by a partition (timeout=None).
    let (pa, pb) = net.socketpair(true);
    let SimAddr::Local(pa_name) = net.local_addr(pa).unwrap() else {
        panic!("expected local");
    };
    let SimAddr::Local(pb_name) = net.local_addr(pb).unwrap() else {
        panic!("expected local");
    };
    net.set_faults(NetFaults {
        base_delay_ns: 25_000_000,
        ..NetFaults::none()
    });
    assert_eq!(
        net.send(pa, b"stalled", clock.now_ns(), &mut tape).unwrap(),
        7
    );
    net.partition_local(&pa_name, &pb_name);
    let p3 = net.create_poller();
    net.poll_register(p3, pb, Interest::READABLE).unwrap();
    // timeout = None must NOT loop forever while in-flight stream chunk is stalled by partition!
    assert!(net.poll(p3, &mut clock, None).unwrap().is_empty());
    assert_eq!(net.in_flight_count(), 1);
    // Healing releases the stalled chunk on the next virtual-clock poll.
    net.heal_local(&pa_name, &pb_name);
    let evs = net.poll(p3, &mut clock, None).unwrap();
    assert_eq!(evs.len(), 1);
    assert_eq!(evs[0].fd, pb);
    assert_eq!(
        net.recv(pb, 16, clock.now_ns(), &mut tape).unwrap(),
        b"stalled"
    );
    assert_eq!(net.in_flight_count(), 0);

    // Closed poller returns InvalidInput without advancing clock.
    let t_before = clock.now_ns();
    net.close_poller(p3);
    assert_eq!(
        net.poll(p3, &mut clock, Some(100_000_000))
            .unwrap_err()
            .kind,
        SimIoKind::InvalidInput
    );
    assert_eq!(clock.now_ns(), t_before);

    net.close_poller(p2);
    net.close_poller(p1);
}

#[test]
fn nonblocking_connect_completes_or_refuses_on_virtual_clock() {
    let mut net = SimNet::new();
    let mut clock = SimClock::new();
    let mut tape = SimTape::fresh(11);

    let lfd = net.listen(SimAddr::loopback_v4(9700), 4).unwrap();
    let poller = SimPoll::new(&mut net);

    // Immediate zero-delay nonblocking connect.
    let (c_imm, ready_now) = net
        .connect_nonblocking(SimAddr::loopback_v4(9700), clock.now_ns(), &mut tape)
        .unwrap();
    assert!(ready_now && net.is_nonblocking(c_imm));
    net.connect_finish(c_imm, clock.now_ns()).unwrap();
    let s_imm = net.accept(lfd, true, clock.now_ns(), &mut tape).unwrap();
    assert_eq!(
        net.send(c_imm, b"imm", clock.now_ns(), &mut tape).unwrap(),
        3
    );
    assert_eq!(
        net.recv(s_imm, 16, clock.now_ns(), &mut tape).unwrap(),
        b"imm"
    );

    // Delayed async connect: InProgress -> Poll wakes writable at exact delay -> connect_finish Ok.
    net.set_faults(NetFaults {
        base_delay_ns: 30_000_000,
        ..NetFaults::none()
    });
    let (c_del, ready_now) = net
        .connect_nonblocking(SimAddr::loopback_v4(9700), clock.now_ns(), &mut tape)
        .unwrap();
    assert!(!ready_now && net.is_nonblocking(c_del));
    assert_eq!(
        net.connect_finish(c_del, clock.now_ns()).unwrap_err().kind,
        SimIoKind::WouldBlock
    );
    assert_eq!(
        net.peer_addr(c_del).unwrap_err().kind,
        SimIoKind::NotConnected
    );

    poller
        .register(&mut net, c_del, Interest::WRITABLE)
        .unwrap();
    assert!(poller
        .poll(&mut net, &mut clock, Some(0))
        .unwrap()
        .is_empty());
    let evs = poller
        .poll(&mut net, &mut clock, Some(100_000_000))
        .unwrap();
    assert_eq!(clock.now_ns(), 30_000_000);
    assert_eq!(evs.len(), 1);
    assert!(evs[0].ready.writable && !evs[0].ready.error);
    net.connect_finish(c_del, clock.now_ns()).unwrap();
    assert_eq!(net.peer_addr(c_del).unwrap(), SimAddr::loopback_v4(9700));
    let s_del = net.accept(lfd, true, clock.now_ns(), &mut tape).unwrap();
    poller.deregister(&mut net, c_del).unwrap();

    // Delayed async connect to closed port -> Poll wakes writable+error+hangup -> ConnectionRefused.
    let (c_ref, ready_now) = net
        .connect_nonblocking(SimAddr::loopback_v4(9799), clock.now_ns(), &mut tape)
        .unwrap();
    assert!(!ready_now);
    poller
        .register(&mut net, c_ref, Interest::WRITABLE)
        .unwrap();
    let evs = poller
        .poll(&mut net, &mut clock, Some(100_000_000))
        .unwrap();
    assert_eq!(clock.now_ns(), 60_000_000);
    assert_eq!(evs.len(), 1);
    assert!(evs[0].ready.writable && evs[0].ready.error && evs[0].ready.hangup);
    assert_eq!(
        net.connect_finish(c_ref, clock.now_ns()).unwrap_err().kind,
        SimIoKind::ConnectionRefused
    );
    poller.deregister(&mut net, c_ref).unwrap();

    // Closing an in-progress client leaks zero sockets and queues zero pending accepts.
    let open_before = net.open_socket_count();
    let (c_cancel, _) = net
        .connect_nonblocking(SimAddr::loopback_v4(9700), clock.now_ns(), &mut tape)
        .unwrap();
    net.close(c_cancel, clock.now_ns()).unwrap();
    clock.advance_ns(50_000_000);
    net.deliver_due(clock.now_ns());
    assert_eq!(net.open_socket_count(), open_before);
    assert_eq!(net.readable_bytes(lfd, clock.now_ns()).unwrap(), 0);

    // Resetting an in-progress client reports ConnectionReset on connect_finish.
    let (c_rst, _) = net
        .connect_nonblocking(SimAddr::loopback_v4(9700), clock.now_ns(), &mut tape)
        .unwrap();
    net.reset_socket(c_rst).unwrap();
    assert_eq!(
        net.connect_finish(c_rst, clock.now_ns()).unwrap_err().kind,
        SimIoKind::ConnectionReset
    );

    let _ = s_del;
    poller.close(&mut net);
}

#[derive(Debug, PartialEq, Eq)]
struct ReplayTranscript {
    stream_received: Vec<u8>,
    stream_send_tries: usize,
    stream_recv_tries: usize,
    dgram_received: Vec<u8>,
    connect_timeouts: usize,
    end_ns: u64,
}

fn run_fault_scenario(tape: &mut impl ChoiceSource) -> ReplayTranscript {
    let mut net = SimNet::new();
    let mut clock = SimClock::new();

    let lfd = net.listen(SimAddr::loopback_v4(9800), 8).unwrap();
    net.set_faults(NetFaults {
        connect_timeout_one_in: 3,
        base_delay_ns: 1_000_000,
        max_jitter_ns: 4_000_000,
        ..NetFaults::none()
    });

    // Retry connect under 1-in-3 connect timeout fault.
    let mut connect_timeouts = 0usize;
    let client = loop {
        match net.connect(SimAddr::loopback_v4(9800), clock.now_ns(), tape) {
            Ok(fd) => break fd,
            Err(e) if e.kind == SimIoKind::TimedOut => {
                connect_timeouts += 1;
                clock.advance_ns(5_000_000);
            }
            Err(e) => panic!("unexpected connect error: {e}"),
        }
    };
    net.set_nonblocking(client, true).unwrap();
    let server = net.accept(lfd, true, clock.now_ns(), tape).unwrap();

    // Stream transfer under short_io + eagain + delay/jitter + virtual-clock SimPoll.
    net.set_faults(NetFaults {
        short_io: true,
        eagain_one_in: 3,
        base_delay_ns: 2_000_000,
        max_jitter_ns: 8_000_000,
        ..NetFaults::none()
    });
    let payload: Vec<u8> = (0u8..=255).cycle().take(2048).collect();
    let poller = SimPoll::new(&mut net);
    poller
        .register(&mut net, server, Interest::READABLE)
        .unwrap();

    let mut off = 0usize;
    let mut stream_send_tries = 0usize;
    let mut stream_recv_tries = 0usize;
    let mut stream_received = Vec::with_capacity(payload.len());

    while off < payload.len() || stream_received.len() < payload.len() {
        if off < payload.len() {
            stream_send_tries += 1;
            let end = (off + 256).min(payload.len());
            match net.send(client, &payload[off..end], clock.now_ns(), tape) {
                Ok(n) => off += n,
                Err(e) if e.kind == SimIoKind::WouldBlock => {}
                Err(e) => panic!("unexpected stream send error: {e}"),
            }
        }
        let evs = poller.poll(&mut net, &mut clock, Some(20_000_000)).unwrap();
        if !evs.is_empty() {
            stream_recv_tries += 1;
            match net.recv(server, 256, clock.now_ns(), tape) {
                Ok(chunk) => stream_received.extend_from_slice(&chunk),
                Err(e) if e.kind == SimIoKind::WouldBlock => {}
                Err(e) => panic!("unexpected stream recv error: {e}"),
            }
        }
    }
    assert_eq!(stream_received, payload);

    // Datagram phase with drop + reorder + jitter.
    let du_srv = net.bind_dgram(SimAddr::loopback_v4(9801)).unwrap();
    let du_cli = net.bind_dgram(SimAddr::loopback_v4(0)).unwrap();
    net.set_faults(NetFaults {
        base_delay_ns: 3_000_000,
        max_jitter_ns: 5_000_000,
        drop_one_in: 4,
        reorder_one_in: 2,
        ..NetFaults::none()
    });
    for i in 0u8..32 {
        net.send_to(
            du_cli,
            SimAddr::loopback_v4(9801),
            &[i],
            clock.now_ns(),
            tape,
        )
        .unwrap();
    }
    clock.advance_ns(50_000_000);
    net.set_faults(NetFaults::none());
    let mut dgram_received = Vec::new();
    while let Ok((_, pkt)) = net.recv_from(du_srv, 8, clock.now_ns(), tape) {
        dgram_received.push(pkt[0]);
    }

    poller.close(&mut net);
    ReplayTranscript {
        stream_received,
        stream_send_tries,
        stream_recv_tries,
        dgram_received,
        connect_timeouts,
        end_ns: clock.now_ns(),
    }
}

#[test]
fn simtape_explore_and_replaying_strict_match_bit_for_bit() {
    let mut explore = SimTape::fresh(0x5EED_BEEF_2026);
    let first = run_fault_scenario(&mut explore);
    let draws = explore.draws().to_vec();
    assert!(
        draws.len() > 50,
        "expected substantial fault draw stream, got {}",
        draws.len()
    );

    let mut strict = SimTape::replaying_strict(draws);
    let second = run_fault_scenario(&mut strict);

    assert_eq!(
        first, second,
        "strict replay must reproduce identical network state"
    );
    assert_eq!(
        strict.check_exact(),
        None,
        "strict replay must consume every recorded draw with zero drift"
    );
}

#[test]
fn simnet_reset_clears_state_and_keeps_poller_ids_monotonic() {
    let mut net = SimNet::new();
    let mut clock = SimClock::new();
    let mut tape = SimTape::fresh(5);

    let p1 = net.create_poller();
    let (a, b) = net.socketpair(true);
    net.poll_register(p1, b, Interest::READABLE).unwrap();
    let configured_faults = NetFaults {
        short_io: true,
        drop_one_in: 5,
        base_delay_ns: 10_000_000,
        ..NetFaults::none()
    };
    net.set_faults(configured_faults);
    net.send(a, b"hi", 0, &mut tape).unwrap();
    net.partition(Endpoint::any(), Endpoint::any());
    net.partition_local("x", "y");
    assert_eq!(net.open_socket_count(), 2);
    assert_eq!(net.in_flight_count(), 1);
    assert_eq!(net.partition_count(), 2);

    net.reset();
    assert_eq!(net.open_socket_count(), 0);
    assert_eq!(net.in_flight_count(), 0);
    assert_eq!(net.partition_count(), 0);
    // D4: reset preserves configured NetFaults (matching SimFs::reset).
    assert_eq!(net.faults(), configured_faults);
    // Old poller id is invalid after reset and new poller gets a strictly larger id.
    assert_eq!(
        net.poll(p1, &mut clock, Some(0)).unwrap_err().kind,
        SimIoKind::InvalidInput
    );
    let p2 = net.create_poller();
    assert!(p2 > p1);
}

#[test]
fn simpoll_returns_events_in_ascending_fd_order_and_types_match_spec() {
    assert!(Endpoint::any().matches(0x0a00_0001, 443));
    assert!(Endpoint::host(SIMNET_LOOPBACK).matches(SIMNET_LOOPBACK, 8080));
    assert!(!Endpoint::host(SIMNET_LOOPBACK).matches(0x0a00_0001, 8080));
    assert!(Endpoint::of(SIMNET_LOOPBACK, 9000).matches(SIMNET_LOOPBACK, 9000));
    assert!(!Endpoint::of(SIMNET_LOOPBACK, 9000).matches(SIMNET_LOOPBACK, 9001));
    assert!(Endpoint::loopback(0).matches(SIMNET_LOOPBACK, 1234));
    assert_eq!(SimAddr::loopback_v4(8080).to_string(), "127.0.0.1:8080");
    assert_eq!(SimAddr::loopback_v6(8080).to_string(), "[::1]:8080");
    assert_eq!(SimAddr::local("svc").to_string(), "local:svc");
    assert_ne!(SockKind::Stream, SockKind::Datagram);
    let _p = Partition {
        from: Endpoint::any(),
        to: Endpoint::loopback(80),
    };
    let _lp = LocalPartition {
        from: "a".to_owned(),
        to: "b".to_owned(),
    };
    assert_eq!(
        Interest::BOTH.edge(),
        Interest {
            readable: true,
            writable: true,
            edge_triggered: true,
        }
    );

    let mut net = SimNet::new();
    let mut clock = SimClock::new();
    let mut tape = SimTape::fresh(7);

    let (a1, b1) = net.socketpair(true);
    let (a2, b2) = net.socketpair(true);
    let (a3, b3) = net.socketpair(true);
    assert!(b1 < b2 && b2 < b3);

    // Register out of order, send simultaneously at same timestamp, expect ascending FD order.
    let poller = SimPoll::new(&mut net);
    poller.register(&mut net, b3, Interest::READABLE).unwrap();
    poller.register(&mut net, b1, Interest::READABLE).unwrap();
    poller.register(&mut net, b2, Interest::READABLE).unwrap();

    net.set_faults(NetFaults {
        base_delay_ns: 10_000_000,
        ..NetFaults::none()
    });
    net.send(a3, b"3", 0, &mut tape).unwrap();
    net.send(a1, b"1", 0, &mut tape).unwrap();
    net.send(a2, b"2", 0, &mut tape).unwrap();

    let evs = poller.poll(&mut net, &mut clock, Some(50_000_000)).unwrap();
    assert_eq!(clock.now_ns(), 10_000_000);
    let fds: Vec<i32> = evs.iter().map(|e| e.fd).collect();
    assert_eq!(fds, vec![b1, b2, b3]);
    poller.close(&mut net);
}

#[test]
fn d2_stream_never_drops_bytes_under_drop_one_in_or_partition() {
    let mut zero = SimTape::replaying(vec![]);

    // Case 1: drop_one_in: 2 on a stream sending AAAA, BBBB, CCCC delivers AAAABBBBCCCC intact.
    {
        let mut net = SimNet::new();
        let (a, b) = net.socketpair(true);
        net.set_faults(NetFaults {
            drop_one_in: 2,
            ..NetFaults::none()
        });
        let mut tape = SimTape::replaying(vec![0, 1, 0]);
        assert_eq!(net.send(a, b"AAAA", 0, &mut tape).unwrap(), 4);
        assert_eq!(net.send(a, b"BBBB", 0, &mut tape).unwrap(), 4);
        assert_eq!(net.send(a, b"CCCC", 0, &mut tape).unwrap(), 4);
        assert_eq!(
            net.recv(b, 100, 0, &mut zero).unwrap(),
            b"AAAABBBBCCCC",
            "drop_one_in must never drop TCP stream bytes"
        );
    }

    // Case 2: send("one-") -> partition -> send("TWO-") -> heal -> send("three") => "one-TWO-three".
    {
        let mut net = SimNet::new();
        let l = net.listen(SimAddr::loopback_v4(80), 0).unwrap();
        let c = net.connect(SimAddr::loopback_v4(80), 0, &mut zero).unwrap();
        let s = net.accept(l, false, 0, &mut zero).unwrap();

        assert_eq!(net.send(c, b"one-", 0, &mut zero).unwrap(), 4);
        net.partition_both(Endpoint::loopback(0), Endpoint::loopback(80));
        assert_eq!(net.send(c, b"TWO-", 0, &mut zero).unwrap(), 4);
        // While partitioned, "TWO-" is held in flight and not yet visible on `s`.
        assert_eq!(net.recv(s, 100, 0, &mut zero).unwrap(), b"one-");
        assert_eq!(
            net.recv(s, 100, 0, &mut zero).unwrap_err().kind,
            SimIoKind::WouldBlock
        );
        assert_eq!(net.in_flight_count(), 1);

        net.heal_all();
        assert_eq!(net.send(c, b"three", 0, &mut zero).unwrap(), 5);
        assert_eq!(
            net.recv(s, 100, 0, &mut zero).unwrap(),
            b"TWO-three",
            "stalled stream bytes must flush in strict FIFO order after heal"
        );
        assert_eq!(net.in_flight_count(), 0);
    }

    // Case 2b: Same exact sequence without intermediate recv delivers "one-TWO-three" in one read.
    {
        let mut net = SimNet::new();
        let l = net.listen(SimAddr::loopback_v4(80), 0).unwrap();
        let c = net.connect(SimAddr::loopback_v4(80), 0, &mut zero).unwrap();
        let s = net.accept(l, false, 0, &mut zero).unwrap();

        assert_eq!(net.send(c, b"one-", 0, &mut zero).unwrap(), 4);
        net.partition_both(Endpoint::loopback(0), Endpoint::loopback(80));
        assert_eq!(net.send(c, b"TWO-", 0, &mut zero).unwrap(), 4);
        net.heal_all();
        assert_eq!(net.send(c, b"three", 0, &mut zero).unwrap(), 5);
        assert_eq!(net.recv(s, 100, 0, &mut zero).unwrap(), b"one-TWO-three");
    }

    // Case 3: base_delay_ns: 100 with chunk "11" in flight when partition activates -> held, not lost -> "112233".
    {
        let mut net = SimNet::new();
        net.set_faults(NetFaults {
            base_delay_ns: 100,
            ..NetFaults::none()
        });
        let l = net.listen(SimAddr::loopback_v4(80), 0).unwrap();
        let c = net.connect(SimAddr::loopback_v4(80), 0, &mut zero).unwrap();
        let s = net.accept(l, false, 0, &mut zero).unwrap();

        assert_eq!(net.send(c, b"11", 0, &mut zero).unwrap(), 2);
        assert_eq!(net.send(c, b"22", 50, &mut zero).unwrap(), 2);
        net.partition_both(Endpoint::loopback(0), Endpoint::loopback(80));
        net.deliver_due(120);
        // Chunk "11" reached its delivery timestamp during partition and must be held, not lost!
        assert_eq!(net.readable_bytes(s, 120).unwrap(), 0);
        assert_eq!(net.in_flight_count(), 2);

        net.heal_all();
        assert_eq!(net.send(c, b"33", 130, &mut zero).unwrap(), 2);
        assert_eq!(
            net.recv(s, 100, 1000, &mut zero).unwrap(),
            b"112233",
            "held in-flight chunk must arrive ahead of later chunks in exact FIFO order"
        );
        assert_eq!(net.in_flight_count(), 0);
    }

    // Case 4: Stream Eof queued during partition is held behind Data and delivered in FIFO order after heal.
    {
        let mut net = SimNet::new();
        let l = net.listen(SimAddr::loopback_v4(81), 0).unwrap();
        let c = net.connect(SimAddr::loopback_v4(81), 0, &mut zero).unwrap();
        let s = net.accept(l, false, 0, &mut zero).unwrap();

        net.partition_both(Endpoint::loopback(0), Endpoint::loopback(81));
        assert_eq!(net.send(c, b"fin-tail", 0, &mut zero).unwrap(), 8);
        net.shutdown_write(c, 0, &mut zero).unwrap();
        assert_eq!(
            net.recv(s, 32, 0, &mut zero).unwrap_err().kind,
            SimIoKind::WouldBlock
        );

        net.heal_all();
        assert_eq!(net.recv(s, 32, 0, &mut zero).unwrap(), b"fin-tail");
        assert_eq!(net.recv(s, 32, 0, &mut zero).unwrap(), b"");
    }
}

#[test]
fn d5_nonblocking_connect_across_partition_resolves_timed_out() {
    let mut zero = SimTape::replaying(vec![]);

    // Exact D5 repro: base_delay_ns: 1000 + symmetric partition -> poll wakes with error+writable,
    // connect_finish returns Err(TimedOut), and no zombie in-flight entry remains.
    {
        let mut net = SimNet::new();
        let mut clk = SimClock::new();
        net.set_faults(NetFaults {
            base_delay_ns: 1000,
            ..NetFaults::none()
        });
        let _l = net.listen(SimAddr::loopback_v4(80), 0).unwrap();
        net.partition_both(Endpoint::loopback(0), Endpoint::loopback(80));

        assert_eq!(
            net.connect(SimAddr::loopback_v4(80), 0, &mut zero)
                .unwrap_err()
                .kind,
            SimIoKind::TimedOut
        );

        let (fd, done) = net
            .connect_nonblocking(SimAddr::loopback_v4(80), 0, &mut zero)
            .unwrap();
        assert!(!done);

        let p = SimPoll::new(&mut net);
        p.register(&mut net, fd, Interest::WRITABLE).unwrap();
        let evs = p.poll(&mut net, &mut clk, Some(10_000_000_000)).unwrap();
        assert_eq!(clk.now_ns(), 1000);
        assert_eq!(evs.len(), 1);
        assert_eq!(evs[0].fd, fd);
        assert!(evs[0].ready.writable && evs[0].ready.error && evs[0].ready.hangup);
        assert_eq!(
            net.connect_finish(fd, clk.now_ns()).unwrap_err().kind,
            SimIoKind::TimedOut
        );
        assert_eq!(net.in_flight_count(), 0);
        p.close(&mut net);
    }

    // Reverse-only directional partition (SYN-ACK blocked) also resolves to TimedOut.
    {
        let mut net = SimNet::new();
        let mut clk = SimClock::new();
        net.set_faults(NetFaults {
            base_delay_ns: 1000,
            ..NetFaults::none()
        });
        let _l = net.listen(SimAddr::loopback_v4(80), 0).unwrap();
        net.partition(Endpoint::loopback(80), Endpoint::loopback(0));

        let (fd, done) = net
            .connect_nonblocking(SimAddr::loopback_v4(80), 0, &mut zero)
            .unwrap();
        assert!(!done);
        let p = SimPoll::new(&mut net);
        p.register(&mut net, fd, Interest::WRITABLE.edge()).unwrap();
        let evs = p.poll(&mut net, &mut clk, None).unwrap();
        assert_eq!(clk.now_ns(), 1000);
        assert_eq!(evs.len(), 1);
        assert!(evs[0].ready.writable && evs[0].ready.error);
        assert_eq!(
            net.connect_finish(fd, clk.now_ns()).unwrap_err().kind,
            SimIoKind::TimedOut
        );
        p.close(&mut net);
    }

    // Zero-delay nonblocking connect across partition fails immediately with TimedOut.
    {
        let mut net = SimNet::new();
        let _l = net.listen(SimAddr::loopback_v4(80), 0).unwrap();
        net.partition_both(Endpoint::loopback(0), Endpoint::loopback(80));
        assert_eq!(
            net.connect_nonblocking(SimAddr::loopback_v4(80), 0, &mut zero)
                .unwrap_err()
                .kind,
            SimIoKind::TimedOut
        );
    }
}

#[test]
fn d6_edge_triggered_poll_does_not_refire_after_partial_read() {
    let mut zero = SimTape::replaying(vec![]);
    let mut net = SimNet::new();
    let mut clk = SimClock::new();

    // Exact D6 sequence: send 10 -> ET poll (1) -> ET poll (0) -> recv 4 -> ET poll (0) -> send 2 -> ET poll (1).
    let (a, b) = net.socketpair(true);
    let p = SimPoll::new(&mut net);
    p.register(&mut net, b, Interest::READABLE.edge()).unwrap();

    assert_eq!(net.send(a, b"0123456789", 0, &mut zero).unwrap(), 10);
    assert_eq!(p.poll(&mut net, &mut clk, Some(0)).unwrap().len(), 1);
    assert_eq!(p.poll(&mut net, &mut clk, Some(0)).unwrap().len(), 0);
    assert_eq!(net.recv(b, 4, 0, &mut zero).unwrap(), b"0123");
    assert_eq!(
        p.poll(&mut net, &mut clk, Some(0)).unwrap().len(),
        0,
        "partial read with no new arrival must not re-fire edge-triggered poll"
    );
    assert_eq!(net.send(a, b"XY", 0, &mut zero).unwrap(), 2);
    assert_eq!(
        p.poll(&mut net, &mut clk, Some(0)).unwrap().len(),
        1,
        "new byte arrival must fire a fresh edge"
    );
    assert_eq!(net.recv(b, 16, 0, &mut zero).unwrap(), b"456789XY");
    assert_eq!(p.poll(&mut net, &mut clk, Some(0)).unwrap().len(), 0);

    // Interest::BOTH.edge(): draining RX completely must NOT spuriously re-fire WRITABLE.
    let (c, d) = net.socketpair(true);
    p.register(&mut net, d, Interest::BOTH.edge()).unwrap();
    assert_eq!(net.send(c, b"hello", 0, &mut zero).unwrap(), 5);
    let evs = p.poll(&mut net, &mut clk, Some(0)).unwrap();
    assert_eq!(evs.len(), 1);
    assert!(evs[0].ready.readable && evs[0].ready.writable);
    assert_eq!(net.recv(d, 5, 0, &mut zero).unwrap(), b"hello");
    assert_eq!(
        p.poll(&mut net, &mut clk, Some(0)).unwrap().len(),
        0,
        "falling readable edge must not spuriously re-fire writable"
    );

    // Datagram ET: popping 1 of 2 queued datagrams must NOT re-fire until a new datagram arrives.
    let du_srv = net.bind_dgram(SimAddr::loopback_v4(9920)).unwrap();
    let du_cli = net.bind_dgram(SimAddr::loopback_v4(0)).unwrap();
    p.register(&mut net, du_srv, Interest::READABLE.edge())
        .unwrap();
    net.send_to(du_cli, SimAddr::loopback_v4(9920), b"d1", 0, &mut zero)
        .unwrap();
    net.send_to(du_cli, SimAddr::loopback_v4(9920), b"d2", 0, &mut zero)
        .unwrap();
    assert_eq!(p.poll(&mut net, &mut clk, Some(0)).unwrap().len(), 1);
    assert_eq!(net.recv_from(du_srv, 16, 0, &mut zero).unwrap().1, b"d1");
    assert_eq!(p.poll(&mut net, &mut clk, Some(0)).unwrap().len(), 0);
    net.send_to(du_cli, SimAddr::loopback_v4(9920), b"d3", 0, &mut zero)
        .unwrap();
    assert_eq!(p.poll(&mut net, &mut clk, Some(0)).unwrap().len(), 1);

    p.close(&mut net);
}

#[test]
fn d7_short_io_does_not_truncate_datagram_send_to() {
    let mut net = SimNet::new();
    net.set_faults(NetFaults {
        short_io: true,
        ..NetFaults::none()
    });
    let u1 = net.bind_dgram(SimAddr::loopback_v4(9930)).unwrap();
    let u2 = net.bind_dgram(SimAddr::loopback_v4(9931)).unwrap();

    // Choice 1 forces 1-byte cap on stream short_io, but datagram send_to/recv_from must stay atomic!
    let mut short_tape = SimTape::replaying(vec![1, 1, 1, 1]);
    let sent = net
        .send_to(
            u1,
            SimAddr::loopback_v4(9931),
            b"WHOLE-DATAGRAM",
            0,
            &mut short_tape,
        )
        .unwrap();
    assert_eq!(sent, 14);
    let (info, payload) = net.recv_from(u2, 100, 0, &mut short_tape).unwrap();
    assert_eq!(payload, b"WHOLE-DATAGRAM");
    assert!(!info.truncated);

    // Receive-side max_len truncation still truncates and sets truncated == true.
    let mut tape = SimTape::fresh(42);
    assert_eq!(
        net.send_to(
            u1,
            SimAddr::loopback_v4(9931),
            b"WHOLE-DATAGRAM",
            0,
            &mut tape
        )
        .unwrap(),
        14
    );
    let (info_trunc, payload_trunc) = net.recv_from(u2, 5, 0, &mut tape).unwrap();
    assert_eq!(payload_trunc, b"WHOLE");
    assert!(info_trunc.truncated);
}

#[test]
fn half_open_peer_eof_reports_hangup_only_when_both_directions_closed() {
    let mut zero = SimTape::replaying(vec![]);
    let mut net = SimNet::new();
    let mut clk = SimClock::new();

    let (a, b) = net.socketpair(true);
    let p = SimPoll::new(&mut net);
    p.register(&mut net, b, Interest::READABLE).unwrap();

    // Peer half-closes write side: b sees readable=true, hangup=false (can still write to a!).
    net.shutdown_write(a, 0, &mut zero).unwrap();
    let evs = p.poll(&mut net, &mut clk, Some(0)).unwrap();
    assert_eq!(evs.len(), 1);
    assert!(evs[0].ready.readable);
    assert!(!evs[0].ready.hangup);
    assert!(!evs[0].ready.error);

    // Consuming EOF still leaves half-open socket writable without hangup.
    assert_eq!(net.recv(b, 16, 0, &mut zero).unwrap(), b"");
    let evs_after = p.poll(&mut net, &mut clk, Some(0)).unwrap();
    assert_eq!(evs_after.len(), 1);
    assert!(evs_after[0].ready.readable && !evs_after[0].ready.hangup);
    assert_eq!(net.send(b, b"reply", 0, &mut zero).unwrap(), 5);
    assert_eq!(net.recv(a, 16, 0, &mut zero).unwrap(), b"reply");

    // Once b ALSO closes its write side, BOTH directions are closed -> hangup=true!
    net.shutdown_write(b, 0, &mut zero).unwrap();
    let evs_hup = p.poll(&mut net, &mut clk, Some(0)).unwrap();
    assert_eq!(evs_hup.len(), 1);
    assert!(evs_hup[0].ready.hangup);

    // Reset still reports error=true + hangup=true immediately.
    let (r1, r2) = net.socketpair(true);
    p.register(&mut net, r2, Interest::READABLE).unwrap();
    net.reset_socket(r1).unwrap();
    let evs_rst = p.poll(&mut net, &mut clk, Some(0)).unwrap();
    let r2_ev = evs_rst.iter().find(|e| e.fd == r2).unwrap();
    assert!(r2_ev.ready.error && r2_ev.ready.hangup);

    p.close(&mut net);
}

#[test]
fn ephemeral_port_allocation_wraps_past_u16_max() {
    let span = 65_536usize - usize::from(SIMNET_EPHEMERAL_BASE);

    // UDP v4: allocate through u16::MAX while holding SIMNET_EPHEMERAL_BASE open, then verify
    // wraparound skips the held port and lands on SIMNET_EPHEMERAL_BASE + 1.
    let mut net = SimNet::new();
    let held_fd = net.bind_dgram(SimAddr::loopback_v4(0)).unwrap();
    assert_eq!(
        net.local_addr(held_fd).unwrap().port(),
        SIMNET_EPHEMERAL_BASE
    );
    let mut last_port = SIMNET_EPHEMERAL_BASE;
    for i in 1..span {
        let fd = net.bind_dgram(SimAddr::loopback_v4(0)).unwrap();
        let port = net.local_addr(fd).unwrap().port();
        assert_eq!(port, SIMNET_EPHEMERAL_BASE + i as u16);
        last_port = port;
        net.close(fd, 0).unwrap();
    }
    assert_eq!(last_port, u16::MAX);

    let wrapped_skip_fd = net.bind_dgram(SimAddr::loopback_v4(0)).unwrap();
    assert_eq!(
        net.local_addr(wrapped_skip_fd).unwrap().port(),
        SIMNET_EPHEMERAL_BASE + 1
    );
    net.close(held_fd, 0).unwrap();
    net.close(wrapped_skip_fd, 0).unwrap();

    // TCP v4: sweep full ephemeral range and verify exact wrap back to SIMNET_EPHEMERAL_BASE.
    for i in 0..span {
        let fd = net.listen(SimAddr::loopback_v4(0), 1).unwrap();
        let port = net.local_addr(fd).unwrap().port();
        assert_eq!(port, SIMNET_EPHEMERAL_BASE + i as u16);
        net.close(fd, 0).unwrap();
    }
    let wrapped_tcp_fd = net.listen(SimAddr::loopback_v4(0), 1).unwrap();
    assert_eq!(
        net.local_addr(wrapped_tcp_fd).unwrap().port(),
        SIMNET_EPHEMERAL_BASE
    );
    net.close(wrapped_tcp_fd, 0).unwrap();
    assert_eq!(net.open_socket_count(), 0);
}

#[test]
fn c2_connect_finish_error_stays_sticky_across_repeated_calls() {
    let mut net = SimNet::new();
    let mut clock = SimClock::new();
    let mut zero = SimTape::replaying(vec![]);
    net.set_faults(NetFaults {
        base_delay_ns: 1_000,
        ..NetFaults::none()
    });
    let _lfd = net.listen(SimAddr::loopback_v4(9910), 4).unwrap();
    net.partition_both(Endpoint::loopback(0), Endpoint::loopback(9910));

    let (fd, ready) = net
        .connect_nonblocking(SimAddr::loopback_v4(9910), clock.now_ns(), &mut zero)
        .unwrap();
    assert!(!ready);
    clock.advance_ns(1_000);

    // Repeated connect_finish calls must keep returning TimedOut (never flip to Ok(())).
    assert_eq!(
        net.connect_finish(fd, clock.now_ns()).unwrap_err().kind,
        SimIoKind::TimedOut
    );
    assert_eq!(
        net.connect_finish(fd, clock.now_ns()).unwrap_err().kind,
        SimIoKind::TimedOut
    );
    assert_eq!(
        net.send(fd, b"nope", clock.now_ns(), &mut zero)
            .unwrap_err()
            .kind,
        SimIoKind::TimedOut
    );
    net.close(fd, clock.now_ns()).unwrap();

    // Same sticky error for ConnectionRefused on an unbound port.
    net.heal_all();
    let (rfd, rready) = net
        .connect_nonblocking(SimAddr::loopback_v4(9911), clock.now_ns(), &mut zero)
        .unwrap();
    assert!(!rready);
    clock.advance_ns(1_000);
    assert_eq!(
        net.connect_finish(rfd, clock.now_ns()).unwrap_err().kind,
        SimIoKind::ConnectionRefused
    );
    assert_eq!(
        net.connect_finish(rfd, clock.now_ns()).unwrap_err().kind,
        SimIoKind::ConnectionRefused
    );
    net.close(rfd, clock.now_ns()).unwrap();
}
