//! Cross-subsystem deterministic integration tests for `SimHost` (`SimTape` + `SimClock` +
//! `SimFs` + `SimNet` + `SimPoll`) and the external `ChoiceSource` seam.

use std::collections::BTreeMap;

use glyph_sim::{
    ChoiceSource, Endpoint, Interest, NetFaults, OpenHow, SimAddr, SimFs, SimFsFaults, SimHost,
    SimIoError, SimIoKind, SimNet, SimTape,
};

/// Minimal 3-line external `ChoiceSource` adapter mimicking `glyph_verify::Tape` (all choices `0`
/// = shrunk healthy baseline).
struct ZeroChoiceSource {
    draws: usize,
}

impl ChoiceSource for ZeroChoiceSource {
    fn pick(&mut self, _bound: u64) -> u64 {
        self.draws += 1;
        0
    }
}

#[derive(Debug, PartialEq, Eq)]
struct RunSummary {
    final_now_ns: u64,
    received_records: Vec<Vec<u8>>,
    durable_files: BTreeMap<String, Vec<u8>>,
    short_sends: usize,
    eagains: usize,
}

/// Run a combined network + WAL-on-disk + partition + power-loss scenario on `host`.
fn run_distributed_wal_scenario(host: &mut SimHost) -> RunSummary {
    host.fs.set_faults(SimFsFaults {
        subsector_tear: true,
        ..SimFsFaults::clean()
    });
    host.net.set_faults(NetFaults {
        short_io: true,
        eagain_one_in: 5,
        base_delay_ns: 2_000_000,
        max_jitter_ns: 3_000_000,
        ..NetFaults::none()
    });
    host.env.set("WAL_DIR", "/wal");
    host.fs.create_dir_all("/wal").unwrap();

    let listen_addr = SimAddr::loopback_v4(0);
    let listener = host.net.listen(listen_addr, 8).unwrap();
    let port = host.net.local_addr(listener).unwrap().port();
    let srv_addr = SimAddr::loopback_v4(port);

    let client = host.net_connect(srv_addr).unwrap();
    host.net.set_nonblocking(client, true).unwrap();
    let server = loop {
        match host.net_accept(listener, true) {
            Ok(fd) => break fd,
            Err(e) if e.kind == SimIoKind::WouldBlock => {
                host.advance_ms(1);
            }
            Err(e) => panic!("unexpected accept error: {e}"),
        }
    };

    let poller = host.net.create_poller();
    host.net
        .poll_register(poller, server, Interest::READABLE)
        .unwrap();

    // Prepare 4 distinct framed records (length-prefixed) with payload > 512 bytes to exercise
    // multi-sector + subsector tears alongside short_io partial transfers.
    let payloads: Vec<Vec<u8>> = (0..4u8)
        .map(|idx| vec![idx.wrapping_add(0x30); 700 + usize::from(idx) * 137])
        .collect();
    let mut wire = Vec::new();
    for p in &payloads {
        wire.extend_from_slice(&(p.len() as u32).to_le_bytes());
        wire.extend_from_slice(p);
    }

    let mut sent = 0usize;
    let mut short_sends = 0usize;
    let mut eagains = 0usize;
    let mut recv_buf = Vec::new();
    let mut received_records = Vec::new();
    let mut partitioned_once = false;

    let mut steps = 0usize;
    while received_records.len() < payloads.len() && steps < 20_000 {
        steps += 1;

        // Mid-stream asymmetric partition and heal to exercise delayed delivery + recovery.
        if !partitioned_once && sent > wire.len() / 2 {
            partitioned_once = true;
            let ep_srv = Endpoint::loopback(port);
            let cli_port = host.net.local_addr(client).unwrap().port();
            let ep_cli = Endpoint::loopback(cli_port);
            host.net.partition(ep_cli, ep_srv);
            host.advance_ms(5);
            host.net.heal(ep_cli, ep_srv);
        }

        if sent < wire.len() {
            let chunk = &wire[sent..wire.len().min(sent + 512)];
            match host.net_send(client, chunk) {
                Ok(n) => {
                    if n < chunk.len() {
                        short_sends += 1;
                    }
                    sent += n;
                }
                Err(e) if e.kind == SimIoKind::WouldBlock => {
                    eagains += 1;
                }
                Err(e) => panic!("unexpected send error: {e}"),
            }
        }

        let events = host.net_poll(poller, Some(10_000_000)).unwrap();
        if !events.is_empty() {
            loop {
                match host.net_recv(server, 256) {
                    Ok(chunk) if chunk.is_empty() => break,
                    Ok(chunk) => recv_buf.extend_from_slice(&chunk),
                    Err(e) if e.kind == SimIoKind::WouldBlock => {
                        eagains += 1;
                        break;
                    }
                    Err(e) => panic!("unexpected recv error: {e}"),
                }
            }
        }

        // Decode any complete length-prefixed records and persist them cleanly to SimFs.
        while recv_buf.len() >= 4 {
            let len = u32::from_le_bytes(recv_buf[..4].try_into().unwrap()) as usize;
            if recv_buf.len() < 4 + len {
                break;
            }
            let rec = recv_buf[4..4 + len].to_vec();
            recv_buf.drain(..4 + len);
            let idx = received_records.len();

            // First 3 records use full durable write+fsync+rename+dir-fsync; 4th is left dirty in
            // an unsynced staging file so `crash_fs()` exercises subsector/prefix tear paths.
            if idx < 3 {
                let tmp = format!("/wal/rec_{idx}.tmp");
                let dst = format!("/wal/rec_{idx}.bin");
                let fd = host.fs.open(&tmp, OpenHow::write_create_trunc()).unwrap();
                host.fs.write_fd(fd, &rec).unwrap();
                host.fs.sync(fd).unwrap();
                host.fs.close(fd).unwrap();
                host.fs.rename(&tmp, &dst).unwrap();
                let dfd = host.fs.open("/wal", OpenHow::dir()).unwrap();
                host.fs.sync(dfd).unwrap();
                host.fs.close(dfd).unwrap();
            } else {
                // Pre-create a durable base file then overwrite it unsynced before power loss.
                let base_path = "/wal/checkpoint.bin";
                host.fs.write_atomic(base_path, &vec![0xAA; 1024]).unwrap();
                let fd = host
                    .fs
                    .open(base_path, OpenHow::read_write_create())
                    .unwrap();
                host.fs.write_at(fd, 0, &rec).unwrap();
                // Intentionally omit `sync(fd)` so crash exercises dirty-file tear choices!
            }
            received_records.push(rec);
        }
    }

    assert_eq!(received_records, payloads);

    // Power loss driven by the same shared tape!
    host.crash_fs();
    let durable_files = host.fs.durable_snapshot();

    // All 3 durable renamed+dir-fsynced records MUST survive power loss intact.
    for (idx, expected) in payloads.iter().take(3).enumerate() {
        let path = format!("/wal/rec_{idx}.bin");
        assert_eq!(host.fs.read(&path).unwrap(), *expected);
    }

    RunSummary {
        final_now_ns: host.now_ns(),
        received_records,
        durable_files,
        short_sends,
        eagains,
    }
}

#[test]
fn sim_host_combined_fs_net_clock_replays_bit_for_bit_strict() {
    let mut explore = SimHost::seeded(0xC0FF_EE42);
    let summary_explore = run_distributed_wal_scenario(&mut explore);
    assert!(summary_explore.short_sends > 0, "expected short_io to fire");
    assert!(
        summary_explore.eagains > 0,
        "expected eagain_one_in to fire"
    );
    assert!(summary_explore.final_now_ns > 0);

    let draws = explore.draws().to_vec();
    let bounds = explore.bounds().to_vec();
    assert!(!draws.is_empty());
    assert_eq!(draws.len(), bounds.len());

    let mut strict = SimHost::replaying_strict_with_bounds(draws, bounds);
    let summary_replay = run_distributed_wal_scenario(&mut strict);

    assert_eq!(summary_explore, summary_replay);
    assert_eq!(strict.check_exact(), None);
}

#[test]
fn external_zero_choice_source_drives_clean_healthy_fs_and_net() {
    let mut zero = ZeroChoiceSource { draws: 0 };

    // SimNet with ALL faults enabled stays 100% healthy (full writes, zero jitter, no resets)
    // when driven by choice 0.
    let mut net = SimNet::new();
    net.set_faults(NetFaults {
        short_io: true,
        eagain_one_in: 2,
        reset_one_in: 2,
        base_delay_ns: 0,
        max_jitter_ns: 1_000_000,
        drop_one_in: 2,
        connect_timeout_one_in: 2,
        reorder_one_in: 2,
    });
    let (a, b) = net.socketpair(true);
    let payload = vec![0x5Au8; 4096];
    let n = net.send(a, &payload, 0, &mut zero).unwrap();
    assert_eq!(n, payload.len());
    let got = net.recv(b, payload.len(), 0, &mut zero).unwrap();
    assert_eq!(got, payload);

    // SimFs with subsector tears enabled keeps durable base bytes cleanly on choice 0.
    let mut fs = SimFs::new(SimFsFaults {
        subsector_tear: true,
        ..SimFsFaults::clean()
    });
    let base = vec![0x11u8; 1024];
    let dirty = vec![0x22u8; 1024];
    fs.write_atomic("/state.bin", &base).unwrap();
    let fd = fs.open("/state.bin", OpenHow::read_write_create()).unwrap();
    fs.write_at(fd, 0, &dirty).unwrap();
    fs.crash_from(&mut zero);
    assert_eq!(fs.read("/state.bin").unwrap(), base);
    assert!(zero.draws > 0);
}

#[test]
fn sim_io_error_converts_cleanly_to_std_io_error() {
    let cases = [
        (SimIoKind::NotFound, std::io::ErrorKind::NotFound),
        (SimIoKind::AlreadyExists, std::io::ErrorKind::AlreadyExists),
        (SimIoKind::WouldBlock, std::io::ErrorKind::WouldBlock),
        (SimIoKind::Interrupted, std::io::ErrorKind::Interrupted),
        (SimIoKind::BrokenPipe, std::io::ErrorKind::BrokenPipe),
        (
            SimIoKind::ConnectionReset,
            std::io::ErrorKind::ConnectionReset,
        ),
        (
            SimIoKind::ConnectionRefused,
            std::io::ErrorKind::ConnectionRefused,
        ),
        (SimIoKind::AddrInUse, std::io::ErrorKind::AddrInUse),
        (SimIoKind::TimedOut, std::io::ErrorKind::TimedOut),
        (SimIoKind::InvalidInput, std::io::ErrorKind::InvalidInput),
        (SimIoKind::NoSpace, std::io::ErrorKind::Other),
    ];
    for (sim_kind, expected_io_kind) in cases {
        let err = SimIoError::new(sim_kind, "/probe");
        assert!(err.to_string().contains(sim_kind.as_str()));
        let io_err: std::io::Error = err.into();
        assert_eq!(io_err.kind(), expected_io_kind);
    }

    // Verify reset_seeded clears state across all subsystems while preserving BOTH FS & Net faults (D4).
    let fs_faults = SimFsFaults {
        subsector_tear: true,
        ..SimFsFaults::clean()
    };
    let net_faults = NetFaults {
        short_io: true,
        base_delay_ns: 500,
        ..NetFaults::none()
    };
    let mut host = SimHost::with_faults(SimTape::fresh(1), fs_faults, net_faults);
    host.advance_ms(42);
    host.fs.write_atomic("/x", b"hi").unwrap();
    let _ = host.net.socketpair(true);
    host.env.set("K", "V");
    let _ = host.tape.pick(10);
    host.reset_seeded(2);
    assert_eq!(host.now_ns(), 0);
    assert!(!host.fs.exists("/x").unwrap());
    assert_eq!(host.net.open_socket_count(), 0);
    assert_eq!(host.env.get("K"), None);
    assert!(host.draws().is_empty());
    assert_eq!(host.fs.faults(), fs_faults);
    assert_eq!(host.net.faults(), net_faults);
    let _ = SimTape::fresh(0);
}
