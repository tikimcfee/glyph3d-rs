//! Unit tests for 1-RTT pipelined reconnect restoration and orthogonal suspend flags.

use super::{mock_welcome, read_raw_frame, ScratchDir};
use crate::client::{subscribe_raw, Event, Termd};
use crate::code;
use crate::frame::{self, ty, FrameDecoder};
use crate::msg::{EndedInfo, ExitStatus, Role, Subscribe, Suspend, WireError};
use crate::paths::Target;
use std::io::Write;
use std::os::unix::net::UnixListener;
use std::sync::mpsc;
use std::thread;
use std::time::Duration;

#[test]
fn reconnect_writes_all_24_resubscribes_before_the_first_reply() {
    const N: usize = 24;
    let scratch = ScratchDir::new("pipe24");
    let listener = UnixListener::bind(scratch.socket()).unwrap();
    let (drop_s1_tx, drop_s1_rx) = mpsc::channel::<()>();

    let server = thread::spawn(move || {
        let (mut s1, _) = listener.accept().unwrap();
        let mut dec1 = FrameDecoder::default();
        let _ = read_raw_frame(&mut s1, &mut dec1).unwrap();
        s1.write_all(&frame::encode_json(
            ty::WELCOME,
            0,
            &mock_welcome("inst-pipe", 1, 16 << 20),
        ))
        .unwrap();

        for idx in 0..N {
            let f = read_raw_frame(&mut s1, &mut dec1).unwrap();
            let v: serde_json::Value = serde_json::from_slice(&f.payload).unwrap();
            assert_eq!(v["op"], "subscribe");
            let req = v["req"].as_u64().unwrap();
            let h = (idx + 1) as u32;
            s1.write_all(&frame::encode_json(
                ty::REPLY,
                0,
                &serde_json::json!({
                    "req": req,
                    "ok": true,
                    "handle": h,
                    "role": "attach",
                    "seq": 1,
                    "cols": 80,
                    "rows": 24,
                    "created_at": 1000 + idx as u64
                }),
            ))
            .unwrap();
        }

        drop_s1_rx.recv().unwrap();
        // Trigger planned restart.
        s1.write_all(&frame::encode_json(
            ty::ERROR,
            0,
            &WireError::new(code::RESTART, "upgrade"),
        ))
        .unwrap();
        drop(s1);

        // Reconnect generation 2: read ALL N subscribes BEFORE replying to ANY of them (a
        // client that waited for reply #1 would deadlock here).
        let (mut s2, _) = listener.accept().unwrap();
        let mut dec2 = FrameDecoder::default();
        let _ = read_raw_frame(&mut s2, &mut dec2).unwrap();
        s2.write_all(&frame::encode_json(
            ty::WELCOME,
            0,
            &mock_welcome("inst-pipe", 2, 16 << 20),
        ))
        .unwrap();

        let mut reqs2 = Vec::with_capacity(N);
        for _ in 0..N {
            let f = read_raw_frame(&mut s2, &mut dec2).unwrap();
            let v: serde_json::Value = serde_json::from_slice(&f.payload).unwrap();
            assert_eq!(v["op"], "subscribe");
            assert_eq!(
                v["role"], "attach",
                "state_events handle re-subscribes Attach"
            );
            assert_eq!(v["state_events"], true);
            assert!(v["last_created_at"].as_u64().is_some());
            reqs2.push((
                v["req"].as_u64().unwrap(),
                v["id"].as_str().unwrap().to_owned(),
            ));
        }
        for (idx, (req, id)) in reqs2.iter().enumerate() {
            if id == "t23" {
                // Simulate offline exit carrying exact 1.10 `WireError.ended`.
                let ended_err = WireError::no_terminal_ended(
                    "terminal exited offline",
                    EndedInfo {
                        at_ms: 999_000,
                        exit: Some(ExitStatus {
                            code: Some(0),
                            signal: None,
                        }),
                    },
                );
                s2.write_all(&frame::encode_json(
                    ty::REPLY,
                    0,
                    &serde_json::json!({"req": req, "ok": false, "error": ended_err}),
                ))
                .unwrap();
            } else {
                let h = (idx + 1) as u32;
                s2.write_all(&frame::encode_json(
                    ty::REPLY,
                    0,
                    &serde_json::json!({
                        "req": req,
                        "ok": true,
                        "handle": h,
                        "role": "attach",
                        "seq": 2,
                        "cols": 80,
                        "rows": 24,
                        "created_at": 1000 + idx as u64
                    }),
                ))
                .unwrap();
            }
        }
        let _ = read_raw_frame(&mut s2, &mut dec2);
    });

    let client = Termd::connect(&Target::socket(scratch.socket()), "ut", Box::new(|| {})).unwrap();
    let reqs: Vec<Subscribe> = (0..N)
        .map(|i| Subscribe {
            state_events: Some(true),
            ..subscribe_raw(format!("t{i}"), Role::Own)
        })
        .collect();
    for (i, req) in reqs.iter().enumerate() {
        let sub = client.subscribe_with(req).unwrap();
        assert_eq!(sub.handle, (i + 1) as u32);
        assert_eq!(sub.created_at, Some(1000 + i as u64));
    }

    drop_s1_tx.send(()).unwrap();
    let ev1 = client
        .events()
        .recv_timeout(Duration::from_secs(3))
        .unwrap();
    assert!(matches!(ev1, Event::Reconnecting { planned: true, .. }));
    let ev2 = client
        .events()
        .recv_timeout(Duration::from_secs(3))
        .unwrap();
    assert!(matches!(
        ev2,
        Event::Reconnected {
            restart: true,
            generation: Some(2),
            ..
        }
    ));
    let ev3 = client
        .events()
        .recv_timeout(Duration::from_secs(3))
        .unwrap();
    assert!(matches!(
        ev3,
        Event::Closed {
            handle: 24,
            ended: Some(EndedInfo {
                at_ms: 999_000,
                exit: Some(ExitStatus {
                    code: Some(0),
                    signal: None,
                }),
            }),
        }
    ));

    drop(client);
    server.join().unwrap();
}

#[test]
fn reconnect_while_conn_suspended_pipelines_suspend_all_before_subscribes_and_preserves_handle_flags(
) {
    let scratch = ScratchDir::new("susp-ortho");
    let listener = UnixListener::bind(scratch.socket()).unwrap();
    let (restart1_tx, restart1_rx) = mpsc::channel::<()>();
    let (restart2_tx, restart2_rx) = mpsc::channel::<()>();

    let server = thread::spawn(move || {
        // Generation 1: subscribe t1 (visible) and t2 (handle-suspended), receive all:true,
        // send EVENT state with effective you.suspended=true for t1, then ERROR restart.
        let (mut s1, _) = listener.accept().unwrap();
        let mut dec1 = FrameDecoder::default();
        let _ = read_raw_frame(&mut s1, &mut dec1).unwrap();
        s1.write_all(&frame::encode_json(
            ty::WELCOME,
            0,
            &mock_welcome("inst-ortho", 1, 0),
        ))
        .unwrap();

        for idx in 1..=2u32 {
            let f = read_raw_frame(&mut s1, &mut dec1).unwrap();
            let v: serde_json::Value = serde_json::from_slice(&f.payload).unwrap();
            let req = v["req"].as_u64().unwrap();
            assert_eq!(v["op"], "subscribe");
            if idx == 1 {
                assert!(v.get("suspended").is_none());
            } else {
                assert_eq!(v["suspended"], true);
            }
            s1.write_all(&frame::encode_json(
                ty::REPLY,
                0,
                &serde_json::json!({
                    "req": req, "ok": true, "handle": idx, "role": "attach",
                    "seq": 1, "cols": 80, "rows": 24, "created_at": 100 + u64::from(idx)
                }),
            ))
            .unwrap();
        }

        // Receive Op::Suspend { all: true, suspended: true }.
        let sf = read_raw_frame(&mut s1, &mut dec1).unwrap();
        let sv: serde_json::Value = serde_json::from_slice(&sf.payload).unwrap();
        assert_eq!(sv["op"], "suspend");
        assert_eq!(sv["all"], true);
        assert_eq!(sv["suspended"], true);
        s1.write_all(&frame::encode_json(
            ty::REPLY,
            0,
            &serde_json::json!({"req": sv["req"], "ok": true}),
        ))
        .unwrap();

        // Send an EVENT state with effective `you.suspended = true` on handle 1; client MUST
        // NOT copy that effective OR into handle 1's per-handle `handle_suspended` flag!
        s1.write_all(&frame::encode_json(
            ty::EVENT,
            1,
            &serde_json::json!({
                "ev": "state", "ver": 2, "generation": 1, "created_at": 101,
                "cols": 80, "rows": 24,
                "modes": {
                    "alt": false, "mouse": false, "mouse_sgr": false,
                    "bracketed_paste": false, "app_cursor": false, "focus": false
                },
                "title": "", "pwd": "", "owner": null, "last_writer": null,
                "you": { "conn": 10, "role": "attach", "transient": false, "suspended": true }
            }),
        ))
        .unwrap();

        restart1_rx.recv_timeout(Duration::from_secs(5)).unwrap();
        s1.write_all(&frame::encode_json(
            ty::ERROR,
            0,
            &WireError::new(code::RESTART, "upgrade"),
        ))
        .unwrap();
        drop(s1);

        // Generation 2: reconnect burst MUST send `suspend { all: true, suspended: true }`
        // FIRST, then `t1` with `suspended` unset (visible), then `t2` with `suspended: true`!
        let (mut s2, _) = listener.accept().unwrap();
        let mut dec2 = FrameDecoder::default();
        let _ = read_raw_frame(&mut s2, &mut dec2).unwrap();
        s2.write_all(&frame::encode_json(
            ty::WELCOME,
            0,
            &mock_welcome("inst-ortho", 2, 0),
        ))
        .unwrap();

        let mut burst = Vec::new();
        for _ in 0..3 {
            let f = read_raw_frame(&mut s2, &mut dec2).unwrap();
            let v: serde_json::Value = serde_json::from_slice(&f.payload).unwrap();
            burst.push(v);
        }
        assert_eq!(
            burst[0]["op"], "suspend",
            "first request in conn-suspended reconnect burst must be Op::Suspend(all=true)"
        );
        assert_eq!(burst[0]["all"], true);
        assert_eq!(burst[0]["suspended"], true);
        assert!(burst[0].get("handle").is_none());

        let sub1 = burst.iter().find(|v| v["id"] == "t1").unwrap();
        let sub2 = burst.iter().find(|v| v["id"] == "t2").unwrap();
        assert!(
            sub1.get("suspended").is_none() || sub1["suspended"] == false,
            "visible handle t1 must NOT be resubscribed with handle_suspended=true: {sub1}"
        );
        assert_eq!(
            sub2["suspended"], true,
            "individually hidden handle t2 must keep handle_suspended=true: {sub2}"
        );

        s2.write_all(&frame::encode_json(
            ty::REPLY,
            0,
            &serde_json::json!({"req": burst[0]["req"], "ok": true}),
        ))
        .unwrap();
        for (h, sub) in [(1u32, sub1), (2u32, sub2)] {
            s2.write_all(&frame::encode_json(
                ty::REPLY,
                0,
                &serde_json::json!({
                    "req": sub["req"], "ok": true, "handle": h, "role": "attach",
                    "seq": 2, "cols": 80, "rows": 24, "created_at": 100 + u64::from(h)
                }),
            ))
            .unwrap();
        }

        // Now receive `suspend { all: true, suspended: false }` -> MUST clear conn_suspended
        // ONLY and MUST NOT clear t2's per-handle `handle_suspended`!
        let uf = read_raw_frame(&mut s2, &mut dec2).unwrap();
        let uv: serde_json::Value = serde_json::from_slice(&uf.payload).unwrap();
        assert_eq!(uv["op"], "suspend");
        assert_eq!(uv["all"], true);
        assert_eq!(uv["suspended"], false);
        s2.write_all(&frame::encode_json(
            ty::REPLY,
            0,
            &serde_json::json!({"req": uv["req"], "ok": true}),
        ))
        .unwrap();

        restart2_rx.recv_timeout(Duration::from_secs(5)).unwrap();
        s2.write_all(&frame::encode_json(
            ty::ERROR,
            0,
            &WireError::new(code::RESTART, "upgrade2"),
        ))
        .unwrap();
        drop(s2);

        // Generation 3: conn_suspended is now false (no suspend frame in burst), t1 stays
        // unsuspended, and t2 STILL carries per-handle `suspended: true`!
        let (mut s3, _) = listener.accept().unwrap();
        let mut dec3 = FrameDecoder::default();
        let _ = read_raw_frame(&mut s3, &mut dec3).unwrap();
        s3.write_all(&frame::encode_json(
            ty::WELCOME,
            0,
            &mock_welcome("inst-ortho", 3, 0),
        ))
        .unwrap();
        let mut burst3 = Vec::new();
        for _ in 0..2 {
            let f = read_raw_frame(&mut s3, &mut dec3).unwrap();
            let v: serde_json::Value = serde_json::from_slice(&f.payload).unwrap();
            burst3.push(v);
        }
        assert!(
            burst3.iter().all(|v| v["op"] == "subscribe"),
            "no conn_suspended frame expected after all=false: {burst3:?}"
        );
        let s3_t1 = burst3.iter().find(|v| v["id"] == "t1").unwrap();
        let s3_t2 = burst3.iter().find(|v| v["id"] == "t2").unwrap();
        assert!(s3_t1.get("suspended").is_none() || s3_t1["suspended"] == false);
        assert_eq!(
            s3_t2["suspended"], true,
            "all=false must NOT wipe t2's orthogonal per-handle suspended flag: {s3_t2}"
        );
        for (h, sub) in [(1u32, s3_t1), (2u32, s3_t2)] {
            s3.write_all(&frame::encode_json(
                ty::REPLY,
                0,
                &serde_json::json!({
                    "req": sub["req"], "ok": true, "handle": h, "role": "attach",
                    "seq": 3, "cols": 80, "rows": 24, "created_at": 100 + u64::from(h)
                }),
            ))
            .unwrap();
        }
        let _ = read_raw_frame(&mut s3, &mut dec3);
    });

    let client = Termd::connect(&Target::socket(scratch.socket()), "ut", Box::new(|| {})).unwrap();
    let s1 = client
        .subscribe_with(&Subscribe {
            state_events: Some(true),
            ..subscribe_raw("t1", Role::Attach)
        })
        .unwrap();
    assert_eq!(s1.handle, 1);
    let s2 = client
        .subscribe_with(&Subscribe {
            state_events: Some(true),
            suspended: Some(true),
            ..subscribe_raw("t2", Role::Attach)
        })
        .unwrap();
    assert_eq!(s2.handle, 2);

    client
        .suspend(&Suspend {
            handle: None,
            all: Some(true),
            suspended: true,
        })
        .unwrap();
    // Wait for the effective-suspended `EVENT state` on handle 1 before restarting.
    let ev = client
        .events()
        .recv_timeout(Duration::from_secs(3))
        .unwrap();
    assert!(matches!(ev, Event::State { handle: 1, .. }));

    restart1_tx.send(()).unwrap();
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

    client
        .suspend(&Suspend {
            handle: None,
            all: Some(true),
            suspended: false,
        })
        .unwrap();
    restart2_tx.send(()).unwrap();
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
