//! Unit tests for `Mode::Cells` routing, protocol 1.15 pacing, `FRAME_ACK`, and `lagged` repaint.

use super::{cells_welcome, mock_welcome, read_raw_frame, reply_subscribe, ScratchDir};
use crate::client::{subscribe_cells, subscribe_raw, Event, SubscribeExt, Termd, WelcomeExt};
use crate::code;
use crate::frame::{self, ty, FrameDecoder};
use crate::msg::{Create, Mode, Op, Role, Subscribe, Welcome, WireError};
use crate::paths::Target;
use std::io::Write;
use std::os::unix::net::UnixListener;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{mpsc, Arc};
use std::thread;
use std::time::Duration;

fn sample_cells_frame(seq: u64, frame_id: u64, flags: u32) -> crate::cells::CellsFrame {
    use crate::cells::{CellsFrame, CellsHeader, WireCell, WireRow, WireStyle};
    CellsFrame {
        header: CellsHeader {
            seq,
            frame_id,
            cols: 4,
            rows: 2,
            flags,
            cursor_col: 1,
            cursor_row: 0,
            cursor_flags: CellsHeader::pack_cursor_flags(
                true,
                false,
                false,
                crate::cells::WireCursorShape::Block,
                false,
            ),
            format_ver: crate::cells::CELLS_FORMAT_VER,
            dirty_row_count: 1,
        },
        scroll: None,
        colors: None,
        styles: vec![WireStyle::DEFAULT],
        rows: vec![WireRow {
            row_y: 0,
            flags: 0,
            cells: vec![WireCell {
                content: u32::from('A'),
                style_idx: 0,
                width: 1,
            }],
        }],
        clusters: Vec::new(),
        hyperlinks: None,
    }
}

fn wire_full_payload(frame: &crate::cells::CellsFrame) -> Vec<u8> {
    crate::cells::encode_cells_payload(frame).unwrap()
}

#[test]
fn lagged_event_forwards_and_automatically_requests_repaint() {
    let scratch = ScratchDir::new("lagged");
    let listener = UnixListener::bind(scratch.socket()).unwrap();
    let (repaint_tx, repaint_rx) = mpsc::channel();

    let server = thread::spawn(move || {
        let (mut stream, _) = listener.accept().unwrap();
        let mut dec = FrameDecoder::default();
        let hello = read_raw_frame(&mut stream, &mut dec).unwrap();
        assert_eq!(hello.ty, ty::HELLO);
        stream
            .write_all(&frame::encode_json(
                ty::WELCOME,
                0,
                &mock_welcome("inst-1", 1, 16 << 20),
            ))
            .unwrap();

        let lagged = serde_json::json!({"ev": "lagged", "dropped": 4096, "seq": 8192});
        stream
            .write_all(&frame::encode_json(ty::EVENT, 7, &lagged))
            .unwrap();

        let repaint_req = read_raw_frame(&mut stream, &mut dec).unwrap();
        assert_eq!(repaint_req.ty, ty::REQUEST);
        let body: serde_json::Value = serde_json::from_slice(&repaint_req.payload).unwrap();
        assert_eq!(body["op"], "repaint");
        assert_eq!(body["handle"], 7);
        let req_id = body["req"].as_u64().unwrap();
        stream
            .write_all(&frame::encode_json(
                ty::REPLY,
                0,
                &serde_json::json!({"req": req_id, "ok": true}),
            ))
            .unwrap();
        repaint_tx.send(()).unwrap();
        let _ = read_raw_frame(&mut stream, &mut dec);
    });

    let wakes = Arc::new(AtomicUsize::new(0));
    let wakes_clone = Arc::clone(&wakes);
    let client = Termd::connect(
        &Target::socket(scratch.socket()),
        "ut",
        Box::new(move || {
            wakes_clone.fetch_add(1, Ordering::SeqCst);
        }),
    )
    .unwrap();

    let ev = client
        .events()
        .recv_timeout(Duration::from_secs(2))
        .unwrap();
    assert_eq!(
        ev,
        Event::Lagged {
            handle: 7,
            dropped: 4096,
            seq: 8192
        }
    );
    repaint_rx.recv_timeout(Duration::from_secs(2)).unwrap();
    assert_eq!(wakes.load(Ordering::SeqCst), 1);
    drop(client);
    server.join().unwrap();
}

#[test]
fn subscribe_cells_builds_a_cells_request_without_history_or_flow() {
    let sub = <Subscribe as SubscribeExt>::cells("t1", Role::Attach, None);
    assert_eq!(sub.mode, Mode::Cells);
    assert_eq!(sub.history_rows, None);
    assert_eq!(sub.flow, None);
    assert_eq!(sub.pace_hz, None);
    assert_eq!(
        sub,
        Subscribe {
            mode: Mode::Cells,
            ..subscribe_raw("t1", Role::Attach)
        }
    );
    let json = serde_json::to_value(Op::Subscribe(sub)).unwrap();
    assert_eq!(json["mode"], "cells");
    assert!(json.get("history_rows").is_none(), "{json}");
    assert!(json.get("pace_hz").is_none(), "{json}");

    let paced = subscribe_cells("t1", Role::Own, Some(120));
    assert_eq!(paced.pace_hz, Some(120));
    let paced_json = serde_json::to_value(Op::Subscribe(paced)).unwrap();
    assert_eq!(paced_json["pace_hz"], 120);
}

#[test]
fn cells_frames_route_undecoded_and_lagged_cells_handle_sends_no_repaint() {
    let scratch = ScratchDir::new("cellsroute");
    let listener = UnixListener::bind(scratch.socket()).unwrap();
    let full = sample_cells_frame(10, 1, crate::cells::cells_flags::FULL);
    let wire_full = crate::cells::encode_cells(7, &full).unwrap();
    let server = thread::spawn(move || {
        let (mut stream, _) = listener.accept().unwrap();
        let mut dec = FrameDecoder::default();
        let _hello = read_raw_frame(&mut stream, &mut dec).unwrap();
        stream
            .write_all(&frame::encode_json(ty::WELCOME, 0, &cells_welcome("i", 1)))
            .unwrap();
        let sub = read_raw_frame(&mut stream, &mut dec).unwrap();
        let sub_val: serde_json::Value = serde_json::from_slice(&sub.payload).unwrap();
        assert_eq!(sub_val["op"], "subscribe");
        assert_eq!(sub_val["mode"], "cells");
        reply_subscribe(&mut stream, &sub_val, 7);
        stream.write_all(&wire_full).unwrap();
        let clip_write = serde_json::json!({"ev": "clipboard", "selection": "c", "text": "hello"});
        stream
            .write_all(&frame::encode_json(ty::EVENT, 7, &clip_write))
            .unwrap();
        let clip_clear = serde_json::json!({"ev": "clipboard", "selection": "p", "text": ""});
        stream
            .write_all(&frame::encode_json(ty::EVENT, 7, &clip_clear))
            .unwrap();
        let clip_oversized = serde_json::json!({
            "ev": "clipboard",
            "selection": "c",
            "text": "x".repeat(g3d_wire::msg::MAX_CLIPBOARD_BYTES + 1),
        });
        stream
            .write_all(&frame::encode_json(ty::EVENT, 7, &clip_oversized))
            .unwrap();
        let lagged = serde_json::json!({"ev": "lagged", "dropped": 4096, "seq": 8192});
        stream
            .write_all(&frame::encode_json(ty::EVENT, 7, &lagged))
            .unwrap();
        // A trailing event: once the client has it, the reader finished `lagged`.
        stream
            .write_all(&frame::encode_json(
                ty::EVENT,
                7,
                &serde_json::json!({"ev": "bell"}),
            ))
            .unwrap();
        // The very next request must be the client's ping, not an `Op::Repaint`.
        let next = read_raw_frame(&mut stream, &mut dec).unwrap();
        let next_val: serde_json::Value = serde_json::from_slice(&next.payload).unwrap();
        assert_eq!(next_val["op"], "ping", "unexpected request {next_val}");
        stream
            .write_all(&frame::encode_json(
                ty::REPLY,
                0,
                &serde_json::json!({"req": next_val["req"], "ok": true}),
            ))
            .unwrap();
        let _ = read_raw_frame(&mut stream, &mut dec);
    });

    let client = Termd::connect(&Target::socket(scratch.socket()), "ut", Box::new(|| {})).unwrap();
    let sub = client
        .subscribe_with(&subscribe_cells("t1", Role::Attach, None))
        .unwrap();
    assert_eq!(sub.handle, 7);
    let recv = || {
        client
            .events()
            .recv_timeout(Duration::from_secs(3))
            .unwrap()
    };
    let Event::Cells { handle, payload } = recv() else {
        panic!("expected Event::Cells first");
    };
    assert_eq!(handle, 7);
    assert_eq!(payload, wire_full_payload(&full));
    assert_eq!(crate::cells::decode_cells(&payload).unwrap(), full);
    assert_eq!(
        recv(),
        Event::Clipboard {
            handle: 7,
            selection: "c".to_owned(),
            text: "hello".to_owned(),
        }
    );
    assert_eq!(
        recv(),
        Event::Clipboard {
            handle: 7,
            selection: "p".to_owned(),
            text: String::new(),
        }
    );
    assert_eq!(
        recv(),
        Event::Lagged {
            handle: 7,
            dropped: 4096,
            seq: 8192
        }
    );
    assert_eq!(recv(), Event::Bell { handle: 7 });
    client.ping().unwrap();
    drop(client);
    server.join().unwrap();
}

/// A daemon streams cells the way this client reads them from protocol 1.15, where it paces
/// frames by `pace_hz` over an IO sliding window replenished via `FRAME_ACK`.
#[test]
fn a_daemon_paces_cells_from_protocol_1_15() {
    for (proto, has_cells, paces) in [
        ([1, 10], false, false),
        ([1, 13], true, false),
        ([1, 14], true, false),
        ([1, 15], false, false),
        ([1, 15], true, true),
        ([1, 16], true, true),
        ([2, 0], true, true),
    ] {
        let mut w = mock_welcome("i", 1, 16 << 20);
        w.proto = proto;
        w.features.retain(|f| f != "cells");
        if has_cells {
            w.features.push("cells".into());
        }
        assert_eq!(w.paces_cells(), paces, "{proto:?} cells={has_cells}");
    }
}

/// `frame_ack` writes one `FRAME_ACK` frame per `(handle, count)` entry in order, skips zero
/// counts, and chunks counts above `u16::MAX`.
#[test]
fn frame_ack_sends_per_handle_counts_skips_zero_and_chunks_above_u16_max() {
    let scratch = ScratchDir::new("frame-ack");
    let listener = UnixListener::bind(scratch.socket()).unwrap();
    let server = thread::spawn(move || {
        let (mut s, _) = listener.accept().unwrap();
        let mut dec = FrameDecoder::default();
        let _ = read_raw_frame(&mut s, &mut dec).unwrap();
        s.write_all(&frame::encode_json(ty::WELCOME, 0, &cells_welcome("i", 1)))
            .unwrap();
        let mut seen = Vec::new();
        loop {
            let f = read_raw_frame(&mut s, &mut dec).unwrap();
            if f.ty == ty::FRAME_ACK {
                seen.push((f.stream, frame::parse_frame_ack(&f.payload)));
                continue;
            }
            let v: serde_json::Value = serde_json::from_slice(&f.payload).unwrap();
            assert_eq!(v["op"], "ping");
            let body = serde_json::json!({"req": v["req"], "ok": true});
            s.write_all(&frame::encode_json(ty::REPLY, 0, &body))
                .unwrap();
            return seen;
        }
    });
    let client = Termd::connect(&Target::socket(scratch.socket()), "ut", Box::new(|| {})).unwrap();
    client.frame_ack(&[]).unwrap();
    client.frame_ack(&[(5, 0)]).unwrap();
    client
        .frame_ack(&[(3, 2), (4, 0), (9, 3), (7, u32::from(u16::MAX) + 5)])
        .unwrap();
    client.ping().unwrap();
    assert_eq!(
        server.join().unwrap(),
        [
            (3, Some(2)),
            (9, Some(3)),
            (7, Some(u16::MAX)),
            (7, Some(5)),
        ]
    );
}

/// `frame_ack` writes `FRAME_ACK` unconditionally on a writable connection (no version guard
/// under the writer lock) and drops acks once the connection is closed.
#[test]
fn frame_ack_writes_without_daemon_version_guard_and_drops_when_closed() {
    let scratch = ScratchDir::new("frame-ack-unconditional");
    let listener = UnixListener::bind(scratch.socket()).unwrap();
    let server = thread::spawn(move || {
        let (mut s, _) = listener.accept().unwrap();
        let mut dec = FrameDecoder::default();
        let _ = read_raw_frame(&mut s, &mut dec).unwrap();
        let mut old = cells_welcome("i", 1);
        old.proto = [1, 14];
        s.write_all(&frame::encode_json(ty::WELCOME, 0, &old))
            .unwrap();
        let mut seen = Vec::new();
        while let Some(f) = read_raw_frame(&mut s, &mut dec) {
            if f.ty == ty::FRAME_ACK {
                seen.push((f.stream, frame::parse_frame_ack(&f.payload)));
                continue;
            }
            let v: serde_json::Value = serde_json::from_slice(&f.payload).unwrap();
            assert_eq!(v["op"], "ping");
            let body = serde_json::json!({"req": v["req"], "ok": true});
            s.write_all(&frame::encode_json(ty::REPLY, 0, &body))
                .unwrap();
        }
        seen
    });
    let client = Termd::connect(&Target::socket(scratch.socket()), "ut", Box::new(|| {})).unwrap();
    assert!(!client.welcome().paces_cells());
    client.frame_ack(&[(3, 1)]).unwrap();
    client.ping().unwrap();
    let handle = client.handle();
    drop(client);
    assert_eq!(
        server.join().unwrap(),
        [(3, Some(1))],
        "frame_ack must write directly without a version guard"
    );
    // After close, acks are silently dropped as a no-op.
    handle.frame_ack(&[(3, 1)]).unwrap();
}

/// Subscribing `Mode::Cells` against a daemon older than 1.15 fails immediately with a 1.15
/// upgrade error before writing anything to the socket (both `subscribe_with` and
/// `create_and_subscribe`).
#[test]
fn subscribe_cells_to_daemon_older_than_1_15_fails_with_upgrade_error() {
    let scratch = ScratchDir::new("cells-sub-old");
    let listener = UnixListener::bind(scratch.socket()).unwrap();
    let server = thread::spawn(move || {
        let (mut s, _) = listener.accept().unwrap();
        let mut dec = FrameDecoder::default();
        let _ = read_raw_frame(&mut s, &mut dec).unwrap();
        let mut old = cells_welcome("i", 1);
        old.proto = [1, 14];
        s.write_all(&frame::encode_json(ty::WELCOME, 0, &old))
            .unwrap();
        let mut saw = Vec::new();
        while let Some(f) = read_raw_frame(&mut s, &mut dec) {
            saw.push(f.ty);
        }
        saw
    });
    let client = Termd::connect(&Target::socket(scratch.socket()), "ut", Box::new(|| {})).unwrap();
    let err1 = client
        .subscribe_with(&subscribe_cells("t1", Role::Attach, Some(60)))
        .unwrap_err()
        .to_string();
    assert!(
        err1.contains("1.15") && err1.contains("upgrade"),
        "subscribe_with error missing 1.15/upgrade: {err1}"
    );
    let err2 = client
        .create_and_subscribe(
            &Create {
                id: "t2".into(),
                ..Create::default()
            },
            &subscribe_cells("t2", Role::Own, Some(120)),
        )
        .unwrap_err()
        .to_string();
    assert!(
        err2.contains("1.15") && err2.contains("upgrade"),
        "create_and_subscribe error missing 1.15/upgrade: {err2}"
    );
    drop(client);
    assert!(
        server.join().unwrap().is_empty(),
        "daemon older than 1.15 must receive zero frames for refused cells requests"
    );
}

/// `set_pace` and `set_pace_all` send `Op::SetPace`, update tracked subscriptions, and
/// replay `pace_hz` on `Mode::Cells` handles across `ERROR restart` reconnects (while never
/// sending `pace_hz` for `Mode::Raw` handles).
#[test]
fn set_pace_and_set_pace_all_replay_pace_hz_across_reconnect() {
    let scratch = ScratchDir::new("pace-reconn");
    let listener = UnixListener::bind(scratch.socket()).unwrap();
    let (r1_tx, r1_rx) = mpsc::channel::<()>();
    let (r2_tx, r2_rx) = mpsc::channel::<()>();

    let server = thread::spawn(move || {
        // Generation 1: subscribe t1 (cells, 90 Hz), t2 (cells, default), t3 (raw).
        let (mut s1, _) = listener.accept().unwrap();
        let mut dec1 = FrameDecoder::default();
        let _ = read_raw_frame(&mut s1, &mut dec1).unwrap();
        s1.write_all(&frame::encode_json(
            ty::WELCOME,
            0,
            &cells_welcome("inst-pace", 1),
        ))
        .unwrap();

        let f1 = read_raw_frame(&mut s1, &mut dec1).unwrap();
        let v1: serde_json::Value = serde_json::from_slice(&f1.payload).unwrap();
        assert_eq!(v1["op"], "subscribe");
        assert_eq!(v1["mode"], "cells");
        assert_eq!(v1["pace_hz"], 90);
        reply_subscribe(&mut s1, &v1, 1);

        let f2 = read_raw_frame(&mut s1, &mut dec1).unwrap();
        let v2: serde_json::Value = serde_json::from_slice(&f2.payload).unwrap();
        assert_eq!(v2["op"], "subscribe");
        assert_eq!(v2["mode"], "cells");
        assert!(v2.get("pace_hz").is_none());
        reply_subscribe(&mut s1, &v2, 2);

        let f3 = read_raw_frame(&mut s1, &mut dec1).unwrap();
        let v3: serde_json::Value = serde_json::from_slice(&f3.payload).unwrap();
        assert_eq!(v3["op"], "subscribe");
        assert_eq!(v3["mode"], "raw");
        reply_subscribe(&mut s1, &v3, 3);

        // Receive set_pace(1, 120).
        let sp = read_raw_frame(&mut s1, &mut dec1).unwrap();
        let spv: serde_json::Value = serde_json::from_slice(&sp.payload).unwrap();
        assert_eq!(spv["op"], "set_pace");
        assert_eq!(spv["handle"], 1);
        assert!(spv.get("all").is_none());
        assert_eq!(spv["hz"], 120);
        s1.write_all(&frame::encode_json(
            ty::REPLY,
            0,
            &serde_json::json!({"req": spv["req"], "ok": true}),
        ))
        .unwrap();

        r1_rx.recv_timeout(Duration::from_secs(5)).unwrap();
        s1.write_all(&frame::encode_json(
            ty::ERROR,
            0,
            &WireError::new(code::RESTART, "upgrade1"),
        ))
        .unwrap();
        drop(s1);

        // Generation 2: reconnect burst must replay pace_hz=120 on t1, none on t2, none on t3.
        let (mut s2, _) = listener.accept().unwrap();
        let mut dec2 = FrameDecoder::default();
        let _ = read_raw_frame(&mut s2, &mut dec2).unwrap();
        s2.write_all(&frame::encode_json(
            ty::WELCOME,
            0,
            &cells_welcome("inst-pace", 2),
        ))
        .unwrap();
        let mut burst2 = Vec::new();
        for _ in 0..3 {
            let f = read_raw_frame(&mut s2, &mut dec2).unwrap();
            burst2.push(serde_json::from_slice::<serde_json::Value>(&f.payload).unwrap());
        }
        let b2_t1 = burst2.iter().find(|v| v["id"] == "t1").unwrap();
        let b2_t2 = burst2.iter().find(|v| v["id"] == "t2").unwrap();
        let b2_t3 = burst2.iter().find(|v| v["id"] == "t3").unwrap();
        assert_eq!(b2_t1["pace_hz"], 120, "t1 must replay updated pace_hz");
        assert!(b2_t2.get("pace_hz").is_none(), "t2 stays default: {b2_t2}");
        assert!(
            b2_t3.get("pace_hz").is_none(),
            "raw t3 has no pace_hz: {b2_t3}"
        );
        reply_subscribe(&mut s2, b2_t1, 1);
        reply_subscribe(&mut s2, b2_t2, 2);
        reply_subscribe(&mut s2, b2_t3, 3);

        // Receive set_pace_all(240).
        let spa = read_raw_frame(&mut s2, &mut dec2).unwrap();
        let spav: serde_json::Value = serde_json::from_slice(&spa.payload).unwrap();
        assert_eq!(spav["op"], "set_pace");
        assert!(spav.get("handle").is_none());
        assert_eq!(spav["all"], true);
        assert_eq!(spav["hz"], 240);
        s2.write_all(&frame::encode_json(
            ty::REPLY,
            0,
            &serde_json::json!({"req": spav["req"], "ok": true}),
        ))
        .unwrap();

        r2_rx.recv_timeout(Duration::from_secs(5)).unwrap();
        s2.write_all(&frame::encode_json(
            ty::ERROR,
            0,
            &WireError::new(code::RESTART, "upgrade2"),
        ))
        .unwrap();
        drop(s2);

        // Generation 3: both cells handles replay pace_hz=240; raw handle stays without pace_hz.
        let (mut s3, _) = listener.accept().unwrap();
        let mut dec3 = FrameDecoder::default();
        let _ = read_raw_frame(&mut s3, &mut dec3).unwrap();
        s3.write_all(&frame::encode_json(
            ty::WELCOME,
            0,
            &cells_welcome("inst-pace", 3),
        ))
        .unwrap();
        let mut burst3 = Vec::new();
        for _ in 0..3 {
            let f = read_raw_frame(&mut s3, &mut dec3).unwrap();
            burst3.push(serde_json::from_slice::<serde_json::Value>(&f.payload).unwrap());
        }
        let b3_t1 = burst3.iter().find(|v| v["id"] == "t1").unwrap();
        let b3_t2 = burst3.iter().find(|v| v["id"] == "t2").unwrap();
        let b3_t3 = burst3.iter().find(|v| v["id"] == "t3").unwrap();
        assert_eq!(b3_t1["pace_hz"], 240, "t1 must replay set_pace_all");
        assert_eq!(b3_t2["pace_hz"], 240, "t2 must replay set_pace_all");
        assert!(b3_t3.get("pace_hz").is_none(), "raw t3 must omit pace_hz");
        reply_subscribe(&mut s3, b3_t1, 1);
        reply_subscribe(&mut s3, b3_t2, 2);
        reply_subscribe(&mut s3, b3_t3, 3);
        let _ = read_raw_frame(&mut s3, &mut dec3);
    });

    let client = Termd::connect(&Target::socket(scratch.socket()), "ut", Box::new(|| {})).unwrap();
    let s1 = client
        .subscribe_with(&subscribe_cells("t1", Role::Attach, Some(90)))
        .unwrap();
    let s2 = client
        .subscribe_with(&subscribe_cells("t2", Role::Attach, None))
        .unwrap();
    let s3 = client
        .subscribe_with(&subscribe_raw("t3", Role::Attach))
        .unwrap();
    assert_eq!((s1.handle, s2.handle, s3.handle), (1, 2, 3));

    client.set_pace(s1.handle, 120).unwrap();
    r1_tx.send(()).unwrap();
    loop {
        if let Event::Reconnected {
            generation: Some(2),
            ..
        } = client
            .events()
            .recv_timeout(Duration::from_secs(3))
            .unwrap()
        {
            break;
        }
    }

    client.set_pace_all(240).unwrap();
    r2_tx.send(()).unwrap();
    loop {
        if let Event::Reconnected {
            generation: Some(3),
            ..
        } = client
            .events()
            .recv_timeout(Duration::from_secs(3))
            .unwrap()
        {
            break;
        }
    }
    drop(client);
    server.join().unwrap();
}

#[test]
fn reconnect_of_cells_handle_to_a_daemon_without_cells_fails_with_upgrade_error() {
    let mut no_cells = mock_welcome("i", 2, 16 << 20);
    no_cells.proto = [1, 10];
    reconnect_cells_refuses_older_daemon("cellsdown", no_cells);
}

/// A daemon older than 1.15 that advertises `cells` (including 1.14) must be refused on
/// `Mode::Cells` reconnect with a 1.15 upgrade error rather than downgrading to `raw`, and
/// must receive neither `subscribe` nor `FRAME_ACK`.
#[test]
fn reconnect_of_cells_handle_to_a_daemon_older_than_1_15_fails_with_upgrade_error() {
    for proto in [[1, 13], [1, 14]] {
        let mut old = cells_welcome("i", 2);
        old.proto = proto;
        reconnect_cells_refuses_older_daemon(&format!("cellsold-{}", proto[1]), old);
    }
}

fn reconnect_cells_refuses_older_daemon(tag: &str, old: Welcome) {
    let scratch = ScratchDir::new(tag);
    let listener = UnixListener::bind(scratch.socket()).unwrap();
    let (drop_s1_tx, drop_s1_rx) = mpsc::channel::<()>();
    let server = thread::spawn(move || {
        let (mut s1, _) = listener.accept().unwrap();
        let mut dec1 = FrameDecoder::default();
        let _ = read_raw_frame(&mut s1, &mut dec1).unwrap();
        s1.write_all(&frame::encode_json(ty::WELCOME, 0, &cells_welcome("i", 1)))
            .unwrap();
        let sub = read_raw_frame(&mut s1, &mut dec1).unwrap();
        let sub_val: serde_json::Value = serde_json::from_slice(&sub.payload).unwrap();
        assert_eq!(sub_val["mode"], "cells");
        reply_subscribe(&mut s1, &sub_val, 3);
        drop_s1_rx.recv().unwrap();
        drop(s1);

        // The older daemon: answers HELLO with `old` and must see zero frames afterwards.
        let (mut s2, _) = listener.accept().unwrap();
        let mut dec2 = FrameDecoder::default();
        let _ = read_raw_frame(&mut s2, &mut dec2).unwrap();
        s2.write_all(&frame::encode_json(ty::WELCOME, 0, &old))
            .unwrap();
        let mut frames_after_welcome = Vec::new();
        while let Some(f) = read_raw_frame(&mut s2, &mut dec2) {
            frames_after_welcome.push(f.ty);
            if f.ty == ty::REQUEST {
                if let Ok(v) = serde_json::from_slice::<serde_json::Value>(&f.payload) {
                    if v["op"] == "subscribe" {
                        reply_subscribe(&mut s2, &v, 3);
                    }
                }
            }
        }
        frames_after_welcome
    });

    let client = Termd::connect(&Target::socket(scratch.socket()), "ut", Box::new(|| {})).unwrap();
    let sub = client
        .subscribe_with(&subscribe_cells("t1", Role::Attach, Some(60)))
        .unwrap();
    assert_eq!(sub.handle, 3);
    drop_s1_tx.send(()).unwrap();

    let mut saw_reconnecting = false;
    let disconnected_msg = loop {
        match client
            .events()
            .recv_timeout(Duration::from_secs(5))
            .unwrap()
        {
            Event::Reconnecting { .. } => saw_reconnecting = true,
            Event::Disconnected {
                restart: false,
                code: None,
                message,
            } => break message,
            other => panic!("unexpected event on pre-1.15 cells reconnect: {other:?}"),
        }
    };
    assert!(saw_reconnecting);
    assert!(
        disconnected_msg.contains("1.15")
            && disconnected_msg.contains("upgrade")
            && disconnected_msg.contains("t1"),
        "missing 1.15/upgrade/id in disconnect message: {disconnected_msg}"
    );
    // Any subsequent RPC surfaces the same 1.15 upgrade error; frame_ack is a no-op.
    let ping_err = client.ping().unwrap_err().to_string();
    assert!(
        ping_err.contains("1.15") && ping_err.contains("upgrade"),
        "ping error after disconnect: {ping_err}"
    );
    client.frame_ack(&[(3, 1)]).unwrap();
    drop(client);
    assert!(
        server.join().unwrap().is_empty(),
        "older daemon must receive neither subscribe nor FRAME_ACK after WELCOME"
    );
}

/// Explicit `Mode::Raw` subscriptions keep reconnecting cleanly across older (`1.10`,
/// `1.13`, `1.14`) and `1.15` daemons.
#[test]
fn reconnect_of_explicit_raw_handle_succeeds_on_older_and_1_15_daemons() {
    let scratch = ScratchDir::new("raw-reconn");
    let listener = UnixListener::bind(scratch.socket()).unwrap();
    let (drop_tx, drop_rx) = mpsc::channel::<()>();

    let mut w_110 = mock_welcome("i", 2, 16 << 20);
    w_110.proto = [1, 10];
    let mut w_114 = cells_welcome("i", 3);
    w_114.proto = [1, 14];
    let w_115 = cells_welcome("i", 4);
    let welcomes = [cells_welcome("i", 1), w_110, w_114, w_115];

    let server = thread::spawn(move || {
        for (idx, w) in welcomes.into_iter().enumerate() {
            let (mut s, _) = listener.accept().unwrap();
            let mut dec = FrameDecoder::default();
            let _ = read_raw_frame(&mut s, &mut dec).unwrap();
            s.write_all(&frame::encode_json(ty::WELCOME, 0, &w))
                .unwrap();
            let sub = read_raw_frame(&mut s, &mut dec).unwrap();
            let sub_val: serde_json::Value = serde_json::from_slice(&sub.payload).unwrap();
            assert_eq!(sub_val["op"], "subscribe");
            assert_eq!(sub_val["mode"], "raw", "conn {idx}: {sub_val}");
            reply_subscribe(&mut s, &sub_val, 3);
            s.write_all(&frame::encode_output(3, idx as u64 + 1, b"ok"))
                .unwrap();
            drop_rx.recv().unwrap();
            drop(s);
        }
    });

    let client = Termd::connect(&Target::socket(scratch.socket()), "ut", Box::new(|| {})).unwrap();
    let sub = client
        .subscribe_with(&subscribe_raw("t1", Role::Attach))
        .unwrap();
    assert_eq!(sub.handle, 3);

    for conn_idx in 0..4usize {
        let mut saw_reconnected = conn_idx == 0;
        let mut saw_output = false;
        while !(saw_reconnected && saw_output) {
            match client
                .events()
                .recv_timeout(Duration::from_secs(5))
                .unwrap()
            {
                Event::Reconnecting { .. } => {}
                Event::Reconnected { .. } => saw_reconnected = true,
                Event::Output {
                    handle: 3, bytes, ..
                } if bytes == b"ok" => saw_output = true,
                other => panic!("conn {conn_idx}: unexpected {other:?}"),
            }
        }
        drop_tx.send(()).unwrap();
    }
    drop(client);
    server.join().unwrap();
}
