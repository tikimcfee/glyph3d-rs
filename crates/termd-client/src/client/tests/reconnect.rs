//! Unit tests for handshake validation, bus-stream dial framing, reconnect drops, error codes,
//! and redial interruption.

use super::{mock_welcome, read_raw_frame, ScratchDir};
use crate::client::connect::{interrupted_dial, read_json_line_exact, DialOutcome};
use crate::client::{Error, Event, Termd};
use crate::code;
use crate::frame::{self, ty, FrameDecoder};
use crate::msg::{
    Event as WireEvent, Modes, Role, StateEvent, StateReason, StateYou, Suspend, Welcome, WireError,
};
use crate::paths::Target;
use std::io::Write;
use std::os::unix::net::UnixListener;
use std::sync::mpsc;
use std::thread;
use std::time::Duration;

#[test]
fn early_brain_failed_error_before_hello_surfaces_wire_error() {
    let scratch = ScratchDir::new("brainfail");
    let listener = UnixListener::bind(scratch.socket()).unwrap();
    let (done_tx, done_rx) = mpsc::channel();
    let server = thread::spawn(move || {
        let (mut stream, _) = listener.accept().unwrap();
        let err = WireError::new(code::BRAIN_FAILED, "brain crashed 5 times");
        stream
            .write_all(&frame::encode_json(ty::ERROR, 0, &err))
            .unwrap();
        let _ = done_rx.recv_timeout(Duration::from_secs(2));
    });

    let err = Termd::connect(&Target::socket(scratch.socket()), "ut", Box::new(|| {}))
        .err()
        .expect("must fail with brain_failed");
    assert!(err.is_code(code::BRAIN_FAILED), "got {err:?}");
    let _ = done_tx.send(());
    server.join().unwrap();
}

#[test]
fn any_1_x_welcome_is_accepted_and_another_major_is_not() {
    for (tag, proto, accepted) in [
        ("w15", [1, 5], true),
        ("w110", [1, 10], true),
        ("w20", [2, 0], false),
    ] {
        let scratch = ScratchDir::new(tag);
        let listener = UnixListener::bind(scratch.socket()).unwrap();
        let server = thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let mut dec = FrameDecoder::default();
            let _ = read_raw_frame(&mut stream, &mut dec).unwrap();
            let welcome = Welcome {
                proto,
                ..mock_welcome("inst-1", 1, 16 << 20)
            };
            stream
                .write_all(&frame::encode_json(ty::WELCOME, 0, &welcome))
                .unwrap();
            let _ = read_raw_frame(&mut stream, &mut dec);
        });
        let outcome = Termd::connect(&Target::socket(scratch.socket()), "ut", Box::new(|| {}));
        match outcome {
            Ok(client) => {
                assert!(accepted, "a {proto:?} WELCOME was accepted");
                assert_eq!(client.welcome().proto, proto);
                drop(client);
            }
            Err(err) => {
                assert!(!accepted, "a {proto:?} WELCOME was refused: {err}");
                assert!(matches!(err, Error::Protocol(_)), "got {err:?}");
            }
        }
        server.join().unwrap();
    }
}

#[test]
fn bus_stream_dial_handshake_and_error_codes_preserve_raw_termd_framing() {
    let scratch = ScratchDir::new("busdial");
    let sock_path = scratch.0.join("stream.sock");
    let listener = UnixListener::bind(&sock_path).unwrap();

    let server = thread::spawn(move || {
        // Connection 1: `{"ok":false,"code":"timeout","message":"dial timed out"}\n`
        let (mut s1, _) = listener.accept().unwrap();
        let line1 = read_json_line_exact(&mut s1).unwrap();
        let req1: serde_json::Value = serde_json::from_slice(&line1).unwrap();
        assert_eq!(req1["op"], "dial");
        assert_eq!(req1["host"], "peer-a");
        assert_eq!(req1["service"], "termd/agents");
        s1.write_all(b"{\"ok\":false,\"code\":\"timeout\",\"message\":\"dial timed out\"}\n")
            .unwrap();
        drop(s1);

        // Connection 2: `{"ok":true}\n` immediately followed by raw WELCOME + EVENT state in
        // ONE single `write_all` BEFORE reading HELLO so any `BufReader` over-read would
        // consume WELCOME bytes and fail the test!
        let (mut s2, _) = listener.accept().unwrap();
        let line2 = read_json_line_exact(&mut s2).unwrap();
        let req2: serde_json::Value = serde_json::from_slice(&line2).unwrap();
        assert_eq!(req2["service"], "termd/agents");

        let mut combined_reply = b"{\"ok\":true}\n".to_vec();
        combined_reply.extend_from_slice(&frame::encode_json(
            ty::WELCOME,
            0,
            &mock_welcome("inst-remote", 3, 16 << 20),
        ));
        let state_ev = WireEvent::State(Box::new(StateEvent {
            ver: 7,
            generation: 3,
            created_at: 4242,
            cols: 100,
            rows: 32,
            modes: Modes::default(),
            title: "agent-a".into(),
            pwd: "/work".into(),
            owner: None,
            last_writer: None,
            you: StateYou {
                conn: 1,
                role: Role::Attach,
                transient: false,
                lease: None,
                viewport: None,
                suspended: false,
            },
            reason: Some(StateReason::Take),
        }));
        combined_reply.extend_from_slice(&frame::encode_json(ty::EVENT, 9, &state_ev));
        s2.write_all(&combined_reply).unwrap();

        let mut dec = FrameDecoder::default();
        let hello = read_raw_frame(&mut s2, &mut dec).unwrap();
        assert_eq!(hello.ty, ty::HELLO);

        // Expect `Op::Suspend { all: Some(true), suspended: true }`.
        let susp = read_raw_frame(&mut s2, &mut dec).unwrap();
        let sv: serde_json::Value = serde_json::from_slice(&susp.payload).unwrap();
        assert_eq!(sv["op"], "suspend");
        assert_eq!(sv["all"], true);
        assert_eq!(sv["suspended"], true);
        s2.write_all(&frame::encode_json(
            ty::REPLY,
            0,
            &serde_json::json!({"req": sv["req"], "ok": true}),
        ))
        .unwrap();
        let _ = read_raw_frame(&mut s2, &mut dec);
    });

    let target = Target::bus_stream(&sock_path, "peer-a", "agents");
    let err = Termd::connect(&target, "wall", Box::new(|| {}))
        .err()
        .expect("first dial returns timeout");
    assert!(
        matches!(err, Error::BusDial(ref d) if d.code == code::TIMEOUT),
        "got {err:?}"
    );
    assert!(err.is_code(code::TIMEOUT));

    let client = Termd::connect(&target, "wall", Box::new(|| {})).expect("second dial ok");
    assert_eq!(client.welcome().instance.as_deref(), Some("inst-remote"));
    let ev = client
        .events()
        .recv_timeout(Duration::from_secs(2))
        .unwrap();
    assert!(matches!(
        ev,
        Event::State { handle: 9, ref state }
            if state.ver == 7
                && state.created_at == 4242
                && state.cols == 100
                && state.rows == 32
                && state.reason == Some(StateReason::Take)
    ));

    client
        .suspend(&Suspend {
            handle: None,
            all: Some(true),
            suspended: true,
        })
        .unwrap();
    drop(client);
    server.join().unwrap();
}

#[test]
fn unexpected_drop_reconnects_resubscribes_repaints_and_emits_reconnected() {
    let scratch = ScratchDir::new("reconn");
    let listener = UnixListener::bind(scratch.socket()).unwrap();
    let (drop_s1_tx, drop_s1_rx) = mpsc::channel::<()>();

    let server = thread::spawn(move || {
        let (mut s1, _) = listener.accept().unwrap();
        let mut dec1 = FrameDecoder::default();
        let _ = read_raw_frame(&mut s1, &mut dec1).unwrap();
        s1.write_all(&frame::encode_json(
            ty::WELCOME,
            0,
            &mock_welcome("same-inst", 1, 16 << 20),
        ))
        .unwrap();

        let sub_frame = read_raw_frame(&mut s1, &mut dec1).unwrap();
        let sub_val: serde_json::Value = serde_json::from_slice(&sub_frame.payload).unwrap();
        assert_eq!(sub_val["op"], "subscribe");
        let req_id = sub_val["req"].as_u64().unwrap();
        s1.write_all(&frame::encode_json(
            ty::REPLY,
            0,
            &serde_json::json!({
                "req": req_id, "ok": true, "handle": 4, "role": "own", "seq": 0, "cols": 80, "rows": 24
            }),
        ))
        .unwrap();
        drop_s1_rx.recv().unwrap();
        drop(s1);

        let (mut s2, _) = listener.accept().unwrap();
        let mut dec2 = FrameDecoder::default();
        let _ = read_raw_frame(&mut s2, &mut dec2).unwrap();
        s2.write_all(&frame::encode_json(
            ty::WELCOME,
            0,
            &mock_welcome("same-inst", 2, 16 << 20),
        ))
        .unwrap();

        let resub = read_raw_frame(&mut s2, &mut dec2).unwrap();
        let resub_val: serde_json::Value = serde_json::from_slice(&resub.payload).unwrap();
        assert_eq!(resub_val["op"], "subscribe");
        assert_eq!(resub_val["id"], "t1");
        assert_eq!(resub_val["role"], "own");
        let resub_req = resub_val["req"].as_u64().unwrap();
        s2.write_all(&frame::encode_json(
            ty::REPLY,
            0,
            &serde_json::json!({
                "req": resub_req, "ok": true, "handle": 4, "role": "own", "seq": 10, "cols": 80, "rows": 24
            }),
        ))
        .unwrap();
        s2.write_all(&frame::encode_repaint(
            4,
            frame::RepaintHead {
                seq: 10,
                cols: 80,
                rows: 24,
                flags: 0,
            },
            b"restored",
        ))
        .unwrap();

        let next = read_raw_frame(&mut s2, &mut dec2).unwrap();
        let next_val: serde_json::Value = serde_json::from_slice(&next.payload).unwrap();
        assert_eq!(next_val["op"], "ping");
        s2.write_all(&frame::encode_json(
            ty::REPLY,
            0,
            &serde_json::json!({"req": next_val["req"], "ok": true}),
        ))
        .unwrap();
        let _ = read_raw_frame(&mut s2, &mut dec2);
    });

    let client = Termd::connect(&Target::socket(scratch.socket()), "ut", Box::new(|| {})).unwrap();
    let sub = client
        .subscribe("t1", Role::Own, Some((80, 24)), 0)
        .unwrap();
    assert_eq!(sub.handle, 4);
    drop_s1_tx.send(()).unwrap();

    let ev0 = client
        .events()
        .recv_timeout(Duration::from_secs(3))
        .unwrap();
    assert!(matches!(ev0, Event::Reconnecting { planned: false, .. }));

    let ev1 = client
        .events()
        .recv_timeout(Duration::from_secs(3))
        .unwrap();
    assert_eq!(
        ev1,
        Event::Reconnected {
            restart: false,
            instance: Some("same-inst".into()),
            generation: Some(2),
        }
    );

    let ev2 = client
        .events()
        .recv_timeout(Duration::from_secs(3))
        .unwrap();
    assert_eq!(
        ev2,
        Event::Repaint {
            handle: 4,
            seq: 10,
            cols: 80,
            rows: 24,
            view: false,
            bytes: b"restored".to_vec(),
        }
    );

    client.ping().unwrap();
    drop(client);
    server.join().unwrap();
}

#[test]
fn reconnect_preserves_brain_failed_unavailable_and_namespace_reset_codes() {
    {
        let scratch = ScratchDir::new("bfrec");
        let listener = UnixListener::bind(scratch.socket()).unwrap();
        let (done_tx, done_rx) = mpsc::channel();
        let server = thread::spawn(move || {
            let (mut s1, _) = listener.accept().unwrap();
            let mut dec = FrameDecoder::default();
            let _ = read_raw_frame(&mut s1, &mut dec).unwrap();
            s1.write_all(&frame::encode_json(
                ty::WELCOME,
                0,
                &mock_welcome("inst-1", 1, 16 << 20),
            ))
            .unwrap();
            let _ = read_raw_frame(&mut s1, &mut dec);
            s1.write_all(&frame::encode_json(
                ty::ERROR,
                0,
                &WireError::new(code::RESTART, "replacing brain"),
            ))
            .unwrap();
            drop(s1);

            let (mut s2, _) = listener.accept().unwrap();
            s2.write_all(&frame::encode_json(
                ty::ERROR,
                0,
                &WireError::new(code::BRAIN_FAILED, "brain crashed 5 times"),
            ))
            .unwrap();
            let _ = done_rx.recv_timeout(Duration::from_secs(2));
        });

        let client =
            Termd::connect(&Target::socket(scratch.socket()), "ut", Box::new(|| {})).unwrap();
        let _ = client.ping();

        let ev1 = client
            .events()
            .recv_timeout(Duration::from_secs(2))
            .unwrap();
        assert!(matches!(
            &ev1,
            Event::Reconnecting {
                planned: true,
                code: Some(c),
                ..
            } if c == code::RESTART
        ));
        let ev2 = client
            .events()
            .recv_timeout(Duration::from_secs(2))
            .unwrap();
        assert_eq!(
            ev2,
            Event::Disconnected {
                restart: false,
                code: Some(code::BRAIN_FAILED.to_owned()),
                message: "brain crashed 5 times".into(),
            }
        );
        assert!(client.list().unwrap_err().is_code(code::BRAIN_FAILED));
        let _ = done_tx.send(());
        drop(client);
        server.join().unwrap();
    }

    {
        let scratch = ScratchDir::new("nsreset");
        let listener = UnixListener::bind(scratch.socket()).unwrap();
        let server = thread::spawn(move || {
            let (mut s1, _) = listener.accept().unwrap();
            let mut dec = FrameDecoder::default();
            let _ = read_raw_frame(&mut s1, &mut dec).unwrap();
            s1.write_all(&frame::encode_json(
                ty::WELCOME,
                0,
                &mock_welcome("inst-old", 1, 16 << 20),
            ))
            .unwrap();
            drop(s1);

            let (mut s2, _) = listener.accept().unwrap();
            let mut dec2 = FrameDecoder::default();
            let _ = read_raw_frame(&mut s2, &mut dec2).unwrap();
            s2.write_all(&frame::encode_json(
                ty::WELCOME,
                0,
                &mock_welcome("inst-new", 1, 16 << 20),
            ))
            .unwrap();
        });
        let client =
            Termd::connect(&Target::socket(scratch.socket()), "ut", Box::new(|| {})).unwrap();
        let ev1 = client
            .events()
            .recv_timeout(Duration::from_secs(2))
            .unwrap();
        assert!(matches!(ev1, Event::Reconnecting { planned: false, .. }));
        let ev2 = client
            .events()
            .recv_timeout(Duration::from_secs(2))
            .unwrap();
        assert!(matches!(
            &ev2,
            Event::Disconnected {
                restart: false,
                code: Some(c),
                ..
            } if c == code::NAMESPACE_RESET
        ));
        drop(client);
        server.join().unwrap();
    }
}

#[test]
fn redial_aborts_blocked_holder_dial_and_reconnects_fresh() {
    let scratch = ScratchDir::new("redial-hung");
    let listener = UnixListener::bind(scratch.socket()).unwrap();
    let (drop_s1_tx, drop_s1_rx) = mpsc::channel();
    let (hung_tx, hung_rx) = mpsc::channel();
    let server = thread::spawn(move || {
        let (mut s1, _) = listener.accept().unwrap();
        let mut dec1 = FrameDecoder::default();
        let _ = read_raw_frame(&mut s1, &mut dec1).unwrap();
        s1.write_all(&frame::encode_json(
            ty::WELCOME,
            0,
            &mock_welcome("inst-redial", 1, 0),
        ))
        .unwrap();
        // Hold `s1` open until the client finishes asserting `!redial()` while connected.
        if drop_s1_rx.recv_timeout(Duration::from_secs(5)).is_err() {
            return;
        }
        drop(s1);

        let (mut s2, _) = listener.accept().unwrap();
        let mut dec2 = FrameDecoder::default();
        let _ = read_raw_frame(&mut s2, &mut dec2).unwrap();
        let _ = hung_tx.send(());

        let (mut s3, _) = listener.accept().unwrap();
        let mut dec3 = FrameDecoder::default();
        let _ = read_raw_frame(&mut s3, &mut dec3).unwrap();
        s3.write_all(&frame::encode_json(
            ty::WELCOME,
            0,
            &mock_welcome("inst-redial", 2, 0),
        ))
        .unwrap();
        let _ = read_raw_frame(&mut s3, &mut dec3);
        drop(s2);
    });

    let client = Termd::connect(&Target::socket(scratch.socket()), "ut", Box::new(|| {})).unwrap();
    assert!(!client.handle().redial());
    drop_s1_tx.send(()).unwrap();

    let ev1 = client
        .events()
        .recv_timeout(Duration::from_secs(5))
        .unwrap();
    assert!(matches!(ev1, Event::Reconnecting { .. }));
    hung_rx.recv_timeout(Duration::from_secs(5)).unwrap();

    assert!(client.handle().redial());
    let ev2 = client
        .events()
        .recv_timeout(Duration::from_secs(5))
        .unwrap();
    assert!(matches!(
        ev2,
        Event::Reconnected {
            generation: Some(2),
            ..
        }
    ));

    drop(client);
    server.join().unwrap();
}

#[test]
fn a_close_wins_over_a_redial_and_both_over_the_daemons_answer() {
    assert!(matches!(
        interrupted_dial(true, true),
        Some(DialOutcome::Closed)
    ));
    assert!(matches!(
        interrupted_dial(false, true),
        Some(DialOutcome::Redial)
    ));
    assert!(interrupted_dial(false, false).is_none());
}
