//! Unit tests for `status_follow`, intentional namespace exit, and `terminals_follow` feeds.

use super::{
    leaving_daemon, mock_accept, mock_welcome, read_raw_frame, read_request, reply_ok, ScratchDir,
};
use crate::client::{namespace_left, Event, Termd, TerminalsFollowEvent, NAMESPACE_LEFT};
use crate::code;
use crate::frame::{self, ty, FrameDecoder};
use crate::msg::{Role, WireError, PROTO};
use crate::paths::Target;
use std::io::Write;
use std::os::unix::net::UnixListener;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{mpsc, Arc};
use std::thread;
use std::time::Duration;

#[test]
fn error_exiting_ends_at_once_with_the_daemons_message_and_no_reconnect() {
    const LEAVING: &str =
        "the namespace is leaving (stop): its terminals are ended and nothing will listen here";
    let scratch = ScratchDir::new("exiting");
    let listener = UnixListener::bind(scratch.socket()).unwrap();
    let server = leaving_daemon(listener, 1, |stream| {
        stream
            .write_all(&frame::encode_output(4, 7, b"bye"))
            .unwrap();
        let leaving = WireError::new(code::EXITING, LEAVING);
        stream
            .write_all(&frame::encode_json(ty::ERROR, 0, &leaving))
            .unwrap();
    });

    let client = Termd::connect(&Target::socket(scratch.socket()), "ut", Box::new(|| {})).unwrap();
    client
        .subscribe("t1", Role::Own, Some((80, 24)), 0)
        .unwrap();
    let last = client
        .events()
        .recv_timeout(Duration::from_secs(3))
        .unwrap();
    assert_eq!(
        last,
        Event::Output {
            handle: 4,
            seq: 7,
            bytes: b"bye".to_vec()
        }
    );
    let ended = client
        .events()
        .recv_timeout(Duration::from_millis(500))
        .unwrap();
    assert_eq!(
        ended,
        Event::Disconnected {
            restart: false,
            code: Some(code::EXITING.to_owned()),
            message: LEAVING.to_owned(),
        }
    );
    let err = client.list().expect_err("no daemon to ask");
    assert!(err.is_code(code::EXITING), "got {err:?}");
    let (hello, reconnects) = server.join().unwrap();
    assert_eq!(reconnects, 0);
    assert_eq!(hello["proto"], serde_json::json!(PROTO));
}

fn follower_closed_after_a_document(
    tag: &str,
    exiting: bool,
    exit_reason: Option<&'static str>,
) -> (Vec<Event>, usize) {
    let scratch = ScratchDir::new(tag);
    let listener = UnixListener::bind(scratch.socket()).unwrap();
    let server = leaving_daemon(listener, 2, move |stream| {
        for last in [false, exiting] {
            let mut doc = serde_json::json!({
                "ev": "status", "at": 1, "terminals": [], "errors": [],
                "daemon": {"ns": "mock", "instance": "inst-1", "exiting": last},
            });
            if let (true, Some(why)) = (last, exit_reason) {
                doc["daemon"]["exit_reason"] = serde_json::json!(why);
            }
            stream
                .write_all(&frame::encode_json(ty::EVENT, 0, &doc))
                .unwrap();
        }
    });

    let client = Termd::connect(&Target::socket(scratch.socket()), "ut", Box::new(|| {})).unwrap();
    client
        .subscribe("t1", Role::Own, Some((80, 24)), 0)
        .unwrap();
    client.status_follow(Some(500)).unwrap();
    for _ in 0..2 {
        let doc = client
            .events()
            .recv_timeout(Duration::from_secs(3))
            .unwrap();
        assert!(matches!(doc, Event::Status(_)), "got {doc:?}");
    }
    let mut after = Vec::new();
    while let Ok(ev) = client.events().recv_timeout(Duration::from_millis(90)) {
        after.push(ev);
    }
    let (_, reconnects) = server.join().unwrap();
    drop(client);
    (after, reconnects)
}

#[test]
fn a_status_follower_ends_on_the_close_after_its_exiting_document() {
    let (after, reconnects) = follower_closed_after_a_document("exitdoc", true, None);
    assert_eq!(
        after,
        vec![Event::Disconnected {
            restart: false,
            code: Some(code::EXITING.to_owned()),
            message: NAMESPACE_LEFT.to_owned(),
        }]
    );
    assert_eq!(reconnects, 0);

    for (tag, why) in [
        ("exitstop", "stop"),
        ("exitterm", "sigterm"),
        ("exitidle", "idle"),
    ] {
        let (after, reconnects) = follower_closed_after_a_document(tag, true, Some(why));
        assert_eq!(
            after,
            vec![Event::Disconnected {
                restart: false,
                code: Some(code::EXITING.to_owned()),
                message: format!(
                    "the namespace left on purpose ({why}): its terminals are ended and nothing listens there now"
                ),
            }]
        );
        assert_eq!(reconnects, 0, "{why}");
    }
    assert_eq!(namespace_left(Some("two words")), NAMESPACE_LEFT);
    assert_eq!(namespace_left(Some("")), NAMESPACE_LEFT);

    let (after, reconnects) = follower_closed_after_a_document("crashdoc", false, None);
    assert!(
        after.len() == 1 && matches!(after[0], Event::Reconnecting { planned: false, .. }),
        "expected immediate Event::Reconnecting, got {after:?}"
    );
    assert_eq!(reconnects, 1);
}

#[test]
fn terminals_follow_delivers_snapshot_push_events_and_restores_across_reconnect() {
    let scratch = ScratchDir::new("tfollow");
    let listener = UnixListener::bind(scratch.socket()).unwrap();
    let wake_hits = Arc::new(AtomicUsize::new(0));
    let wake_count = Arc::clone(&wake_hits);

    let term_json = |id: &str, handle: u32| {
        serde_json::json!({
            "id": id,
            "handle": handle,
            "pid": 1000 + handle,
            "argv": ["/bin/sh"],
            "cwd": "/tmp",
            "cols": 80,
            "rows": 24,
            "title": id,
            "alt": false,
            "seq": 0,
            "created_at": 1700000000000u64 + u64::from(handle),
            "subscribers": { "own": 0, "attach": 0, "watch": 0 }
        })
    };

    let server = thread::spawn(move || {
        let (mut s1, _) = listener.accept().unwrap();
        let mut dec1 = FrameDecoder::default();
        let _ = read_raw_frame(&mut s1, &mut dec1).unwrap();
        s1.write_all(&frame::encode_json(
            ty::WELCOME,
            0,
            &mock_welcome("inst-tf", 1, 0),
        ))
        .unwrap();

        // 1. Op::TerminalsFollow -> initial snapshot with t1, then push Created/Exited/Closed/Lagged.
        let f = read_raw_frame(&mut s1, &mut dec1).unwrap();
        let v: serde_json::Value = serde_json::from_slice(&f.payload).unwrap();
        assert_eq!(v["op"], "terminals_follow");
        s1.write_all(&frame::encode_json(
            ty::REPLY,
            0,
            &serde_json::json!({
                "req": v["req"],
                "ok": true,
                "terminals": [term_json("t1", 1)]
            }),
        ))
        .unwrap();
        s1.write_all(&frame::encode_json(
            ty::EVENT,
            0,
            &serde_json::json!({
                "ev": "terminal",
                "change": "created",
                "id": "t2",
                "handle": 2,
                "pid": 1002,
                "argv": ["/bin/sh"],
                "cwd": "/tmp",
                "cols": 80,
                "rows": 24,
                "title": "t2",
                "alt": false,
                "seq": 0,
                "created_at": 1700000000002u64,
                "subscribers": { "own": 1, "attach": 0, "watch": 0 }
            }),
        ))
        .unwrap();
        s1.write_all(&frame::encode_json(
            ty::EVENT,
            0,
            &serde_json::json!({
                "ev": "terminal",
                "change": "exited",
                "id": "t2",
                "handle": 2,
                "code": 0,
                "seq": 42
            }),
        ))
        .unwrap();
        s1.write_all(&frame::encode_json(
            ty::EVENT,
            0,
            &serde_json::json!({
                "ev": "terminal",
                "change": "closed",
                "id": "t2",
                "handle": 2
            }),
        ))
        .unwrap();
        s1.write_all(&frame::encode_json(
            ty::EVENT,
            0,
            &serde_json::json!({ "ev": "terminals_lagged" }),
        ))
        .unwrap();

        // 2. Trigger a planned restart -> client must pipeline Op::TerminalsFollow on gen 2.
        let ping = read_raw_frame(&mut s1, &mut dec1).unwrap();
        let pv: serde_json::Value = serde_json::from_slice(&ping.payload).unwrap();
        assert_eq!(pv["op"], "ping");
        s1.write_all(&frame::encode_json(
            ty::REPLY,
            0,
            &serde_json::json!({ "req": pv["req"], "ok": true }),
        ))
        .unwrap();
        s1.write_all(&frame::encode_json(
            ty::ERROR,
            0,
            &WireError::new(code::RESTART, "brain upgrade"),
        ))
        .unwrap();
        drop(s1);

        let (mut s2, _) = listener.accept().unwrap();
        let mut dec2 = FrameDecoder::default();
        let _ = read_raw_frame(&mut s2, &mut dec2).unwrap();
        s2.write_all(&frame::encode_json(
            ty::WELCOME,
            0,
            &mock_welcome("inst-tf", 2, 0),
        ))
        .unwrap();
        let rf = read_raw_frame(&mut s2, &mut dec2).unwrap();
        let rv: serde_json::Value = serde_json::from_slice(&rf.payload).unwrap();
        assert_eq!(rv["op"], "terminals_follow");
        s2.write_all(&frame::encode_json(
            ty::REPLY,
            0,
            &serde_json::json!({
                "req": rv["req"],
                "ok": true,
                "terminals": [term_json("t1", 1), term_json("t3", 3)]
            }),
        ))
        .unwrap();
        s2.write_all(&frame::encode_json(
            ty::EVENT,
            0,
            &serde_json::json!({
                "ev": "namespace",
                "exiting": true,
                "exit_reason": "stop"
            }),
        ))
        .unwrap();

        // 3. Handle explicit terminals_unfollow before EOF.
        let uf = read_raw_frame(&mut s2, &mut dec2).unwrap();
        let uv: serde_json::Value = serde_json::from_slice(&uf.payload).unwrap();
        assert_eq!(uv["op"], "terminals_unfollow");
        s2.write_all(&frame::encode_json(
            ty::REPLY,
            0,
            &serde_json::json!({ "req": uv["req"], "ok": true }),
        ))
        .unwrap();
        drop(s2);
    });

    let client = Termd::connect(
        &Target::socket(scratch.socket()),
        "ut",
        Box::new(move || {
            wake_count.fetch_add(1, Ordering::Relaxed);
        }),
    )
    .unwrap();

    let follow = client.terminals_follow().unwrap();
    assert_eq!(follow.initial().len(), 1);
    assert_eq!(follow.initial()[0].id, "t1");

    match follow.recv_timeout(Duration::from_secs(3)).unwrap() {
        TerminalsFollowEvent::Created(info) => assert_eq!(info.id, "t2"),
        other => panic!("expected Created(t2), got {other:?}"),
    }
    assert_eq!(
        follow.recv_timeout(Duration::from_secs(3)).unwrap(),
        TerminalsFollowEvent::Exited {
            id: "t2".into(),
            handle: 2,
            code: Some(0),
            signal: None,
            seq: 42,
        }
    );
    assert_eq!(
        follow.recv_timeout(Duration::from_secs(3)).unwrap(),
        TerminalsFollowEvent::Closed {
            id: "t2".into(),
            handle: 2,
        }
    );
    assert_eq!(
        follow.recv_timeout(Duration::from_secs(3)).unwrap(),
        TerminalsFollowEvent::Lagged
    );
    // The reader wakes after each send; the ping reply follows the lagged frame on the wire,
    // so once it is back every one of those four wakes has run.
    client.ping().unwrap();
    assert!(wake_hits.load(Ordering::Relaxed) >= 4);
    match follow.recv_timeout(Duration::from_secs(3)).unwrap() {
        TerminalsFollowEvent::Snapshot(list) => {
            let ids: Vec<&str> = list.iter().map(|t| t.id.as_str()).collect();
            assert_eq!(ids, vec!["t1", "t3"]);
        }
        other => panic!("expected reconnect Snapshot, got {other:?}"),
    }
    assert_eq!(
        follow.recv_timeout(Duration::from_secs(3)).unwrap(),
        TerminalsFollowEvent::NamespaceExiting {
            exit_reason: Some("stop".into()),
        }
    );
    follow.unfollow().unwrap();
    drop(client);
    server.join().unwrap();
}

#[test]
fn a_dropped_terminals_follower_unfollows_on_the_next_event() {
    let scratch = ScratchDir::new("tfdrop");
    let listener = UnixListener::bind(scratch.socket()).unwrap();
    let (dropped_tx, dropped_rx) = mpsc::channel::<()>();
    let server = thread::spawn(move || {
        let (mut s, mut dec) = mock_accept(&listener, &mock_welcome("inst-d", 1, 0));
        let req = read_request(&mut s, &mut dec);
        assert_eq!(req["op"], "terminals_follow");
        reply_ok(&mut s, &req, serde_json::json!({ "terminals": [] }));
        dropped_rx.recv().unwrap();
        // A follow event for nobody, then a bell the test waits on: once the bell is out,
        // the reader has handled the follow event before it.
        s.write_all(&frame::encode_json(
            ty::EVENT,
            0,
            &serde_json::json!({ "ev": "terminal", "change": "closed", "id": "t9", "handle": 9 }),
        ))
        .unwrap();
        s.write_all(&frame::encode_json(
            ty::EVENT,
            9,
            &serde_json::json!({ "ev": "bell" }),
        ))
        .unwrap();
        let next = read_request(&mut s, &mut dec);
        assert_eq!(next["op"], "terminals_unfollow", "got {next}");
        let ping = read_request(&mut s, &mut dec);
        assert_eq!(ping["op"], "ping");
        reply_ok(&mut s, &ping, serde_json::json!({}));
    });

    let client = Termd::connect(&Target::socket(scratch.socket()), "ut", Box::new(|| {})).unwrap();
    drop(client.terminals_follow().unwrap());
    dropped_tx.send(()).unwrap();
    assert!(matches!(
        client.events().recv().unwrap(),
        Event::Bell { handle: 9 }
    ));
    client.ping().unwrap();
    assert!(!client.handle.shared.subs.lock().unwrap().terminals_follow);
    server.join().unwrap();
}

#[test]
fn reconnecting_to_a_daemon_without_terminals_follow_ends_the_follower() {
    let scratch = ScratchDir::new("tfgone");
    let listener = UnixListener::bind(scratch.socket()).unwrap();
    let (release_tx, release_rx) = mpsc::channel::<()>();
    let server = thread::spawn(move || {
        let (mut s1, mut dec1) = mock_accept(&listener, &mock_welcome("inst-g", 1, 0));
        let req = read_request(&mut s1, &mut dec1);
        assert_eq!(req["op"], "terminals_follow");
        reply_ok(&mut s1, &req, serde_json::json!({ "terminals": [] }));
        s1.write_all(&frame::encode_json(
            ty::ERROR,
            0,
            &WireError::new(code::RESTART, "brain upgrade"),
        ))
        .unwrap();
        drop(s1);
        let mut old = mock_welcome("inst-g", 2, 0);
        old.features.retain(|f| f != "terminals_follow");
        let (_s2, _dec2) = mock_accept(&listener, &old);
        release_rx.recv().unwrap();
    });

    let client = Termd::connect(&Target::socket(scratch.socket()), "ut", Box::new(|| {})).unwrap();
    let follow = client.terminals_follow().unwrap();
    loop {
        match client.events().recv().unwrap() {
            Event::Reconnected { .. } => break,
            Event::Reconnecting { .. } => {}
            other => panic!("unexpected {other:?}"),
        }
    }
    assert_eq!(follow.try_recv(), Err(mpsc::TryRecvError::Disconnected));
    release_tx.send(()).unwrap();
    drop(client);
    server.join().unwrap();
}
