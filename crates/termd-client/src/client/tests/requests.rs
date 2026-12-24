//! Unit tests for chunked paste, writability, `stop`, request timeouts, detached input keys,
//! and abandoned late subscribes.

use super::{
    accept_and_welcome, key_named, mock_accept, mock_welcome, read_raw_frame, read_request,
    reply_ok, ScratchDir,
};
use crate::client::state::MAX_UNANSWERED_INPUT;
use crate::client::{subscribe_raw, ConnectOptions, Error, Event, Termd};
use crate::code;
use crate::frame::{self, ty, FrameDecoder};
use crate::msg::{Role, WireError};
use crate::paths::Target;
use std::io::Write;
use std::os::unix::net::UnixListener;
use std::sync::{mpsc, Arc};
use std::thread;
use std::time::Duration;

#[test]
fn paste_streams_chunks_with_more_when_frame_limit_is_small() {
    let scratch = ScratchDir::new("paste");
    let listener = UnixListener::bind(scratch.socket()).unwrap();
    let (chunks_tx, chunks_rx) = mpsc::channel();

    let server = thread::spawn(move || {
        let (mut stream, _) = listener.accept().unwrap();
        let mut dec = FrameDecoder::default();
        let _ = read_raw_frame(&mut stream, &mut dec).unwrap();
        stream
            .write_all(&frame::encode_json(
                ty::WELCOME,
                0,
                &mock_welcome("inst-1", 1, 1084),
            ))
            .unwrap();

        let mut received = Vec::new();
        while let Some(req_frame) = read_raw_frame(&mut stream, &mut dec) {
            let val: serde_json::Value = serde_json::from_slice(&req_frame.payload).unwrap();
            assert_eq!(val["op"], "paste");
            let text = val["text"].as_str().unwrap().to_owned();
            let more = val
                .get("more")
                .and_then(serde_json::Value::as_bool)
                .unwrap_or(false);
            let req_id = val["req"].as_u64().unwrap();
            stream
                .write_all(&frame::encode_json(
                    ty::REPLY,
                    0,
                    &serde_json::json!({"req": req_id, "ok": true, "written": text.len()}),
                ))
                .unwrap();
            received.push((text, more));
            if !more {
                break;
            }
        }
        chunks_tx.send(received).unwrap();
        let _ = read_raw_frame(&mut stream, &mut dec);
    });

    let client = Termd::connect(&Target::socket(scratch.socket()), "ut", Box::new(|| {})).unwrap();
    let sample = "héllo-world-from-chunked-paste!";
    client.paste(9, sample).unwrap();

    let chunks = chunks_rx.recv_timeout(Duration::from_secs(2)).unwrap();
    assert!(
        chunks.len() >= 3,
        "expected multiple chunks, got {chunks:?}"
    );
    for (_, more) in &chunks[..chunks.len() - 1] {
        assert!(*more);
    }
    assert!(!chunks.last().unwrap().1);
    let joined: String = chunks.into_iter().map(|(s, _)| s).collect();
    assert_eq!(joined, sample);

    drop(client);
    server.join().unwrap();
}

/// A daemon that stopped reading leaves a writer blocked in `write_all` holding the writer
/// mutex; `is_writable` (what a UI thread asks before queueing a kill) must still answer.
#[test]
fn is_writable_never_waits_on_a_writer_stalled_by_a_daemon_that_stopped_reading() {
    let scratch = ScratchDir::new("stalled");
    let listener = UnixListener::bind(scratch.socket()).unwrap();
    let (release_tx, release_rx) = mpsc::channel::<()>();
    let server = thread::spawn(move || {
        let (mut stream, _) = listener.accept().unwrap();
        let mut dec = FrameDecoder::default();
        let _ = read_raw_frame(&mut stream, &mut dec).unwrap();
        stream
            .write_all(&frame::encode_json(
                ty::WELCOME,
                0,
                &mock_welcome("inst-1", 1, 1084),
            ))
            .unwrap();
        // Stops reading until the test is done, then hangs up.
        let _ = release_rx.recv();
    });

    let client = Termd::connect(&Target::socket(scratch.socket()), "ut", Box::new(|| {})).unwrap();
    let (locked_tx, locked_rx) = mpsc::channel();
    let stalled = {
        let shared = Arc::clone(&client.shared);
        thread::spawn(move || {
            let mut guard = shared.writer.lock().unwrap();
            locked_tx.send(()).unwrap();
            // Far past any socket buffer: blocks until the daemon hangs up.
            let _ = guard.as_mut().unwrap().write_all(&vec![0u8; 64 << 20]);
        })
    };
    locked_rx.recv().unwrap();
    // Before the fix this waited on the writer mutex until the daemon hung up.
    assert!(client.is_writable());

    release_tx.send(()).unwrap();
    server.join().unwrap();
    stalled.join().unwrap();
}

/// A stop asked for while the connection rides a reconnect waits for it, then stops the
/// daemon: it neither fails at once nor ends the reconnect.
#[test]
fn a_stop_during_a_reconnect_waits_for_it() {
    let scratch = ScratchDir::new("stop-reconn");
    let listener = UnixListener::bind(scratch.socket()).unwrap();
    let (go_tx, go_rx) = mpsc::channel::<()>();
    let server = thread::spawn(move || {
        let welcome = frame::encode_json(ty::WELCOME, 0, &mock_welcome("inst-1", 1, 16 << 20));
        let (mut s1, _) = listener.accept().unwrap();
        let mut dec = FrameDecoder::default();
        let _ = read_raw_frame(&mut s1, &mut dec).unwrap();
        s1.write_all(&welcome).unwrap();
        drop(s1);
        // The reconnect's HELLO waits here, unanswered, until the stop is asked for.
        let (mut s2, _) = listener.accept().unwrap();
        let mut dec = FrameDecoder::default();
        let _ = read_raw_frame(&mut s2, &mut dec).unwrap();
        go_rx.recv().unwrap();
        s2.write_all(&welcome).unwrap();
        let stop = read_raw_frame(&mut s2, &mut dec).unwrap();
        let stop: serde_json::Value = serde_json::from_slice(&stop.payload).unwrap();
        assert_eq!(stop["op"], "stop");
        s2.write_all(&frame::encode_json(
            ty::REPLY,
            0,
            &serde_json::json!({"req": stop["req"], "ok": true}),
        ))
        .unwrap();
    });

    let client = Termd::connect(&Target::socket(scratch.socket()), "ut", Box::new(|| {})).unwrap();
    let ev = client.events().recv().unwrap();
    assert!(matches!(ev, Event::Reconnecting { .. }), "got {ev:?}");
    let handle = client.handle();
    let stopper = thread::spawn(move || handle.stop());
    go_tx.send(()).unwrap();
    stopper
        .join()
        .unwrap()
        .expect("the stop waits out the reconnect");
    drop(client);
    server.join().unwrap();
}

/// A stop the daemon refuses leaves the connection writable, so later kills still go out.
#[test]
fn a_refused_stop_leaves_the_connection_writable() {
    let scratch = ScratchDir::new("stopno");
    let listener = UnixListener::bind(scratch.socket()).unwrap();
    let server = thread::spawn(move || {
        let (mut s, mut dec) = mock_accept(&listener, &mock_welcome("inst-s", 1, 0));
        let req = read_request(&mut s, &mut dec);
        assert_eq!(req["op"], "stop");
        let no = serde_json::json!({"req": req["req"], "ok": false, "error": {"code": "busy", "message": "no"}});
        s.write_all(&frame::encode_json(ty::REPLY, 0, &no)).unwrap();
        let kill = read_request(&mut s, &mut dec);
        assert_eq!(kill["op"], "kill");
        reply_ok(&mut s, &kill, serde_json::json!({}));
    });
    let client = Termd::connect(&Target::socket(scratch.socket()), "ut", Box::new(|| {})).unwrap();
    assert!(client.stop().is_err());
    assert!(
        client.is_writable(),
        "a refused stop must not close the connection"
    );
    client.kill("t1").unwrap();
    server.join().unwrap();
}

#[test]
fn request_timeout_unblocks_caller_without_wedging_connection() {
    let scratch = ScratchDir::new("timeout");
    let listener = UnixListener::bind(scratch.socket()).unwrap();
    let server = thread::spawn(move || {
        let (mut stream, _) = listener.accept().unwrap();
        let mut dec = FrameDecoder::default();
        let _ = read_raw_frame(&mut stream, &mut dec).unwrap();
        stream
            .write_all(&frame::encode_json(
                ty::WELCOME,
                0,
                &mock_welcome("inst-1", 1, 16 << 20),
            ))
            .unwrap();
        let first = read_raw_frame(&mut stream, &mut dec).unwrap();
        let first_val: serde_json::Value = serde_json::from_slice(&first.payload).unwrap();
        assert_eq!(first_val["op"], "list");

        let second = read_raw_frame(&mut stream, &mut dec).unwrap();
        let second_val: serde_json::Value = serde_json::from_slice(&second.payload).unwrap();
        assert_eq!(second_val["op"], "ping");
        let req_id = second_val["req"].as_u64().unwrap();
        stream
            .write_all(&frame::encode_json(
                ty::REPLY,
                0,
                &serde_json::json!({"req": req_id, "ok": true}),
            ))
            .unwrap();
        let _ = read_raw_frame(&mut stream, &mut dec);
    });

    let opts = ConnectOptions {
        request_timeout: Duration::from_millis(80),
        ..ConnectOptions::default()
    };
    let client = Termd::connect_with(
        &Target::socket(scratch.socket()),
        "ut",
        opts,
        Box::new(|| {}),
    )
    .unwrap();
    let err = client.list().unwrap_err();
    assert!(
        matches!(err, Error::Timeout { op: "list", .. }),
        "got {err:?}"
    );

    client.set_request_timeout(Duration::from_secs(2));
    client.ping().unwrap();
    drop(client);
    server.join().unwrap();
}

#[test]
fn send_key_writes_each_key_without_the_answer_to_the_one_before() {
    let scratch = ScratchDir::new("sendkey");
    let listener = UnixListener::bind(scratch.socket()).unwrap();
    let server = thread::spawn(move || {
        let (mut stream, mut dec) = accept_and_welcome(&listener);
        // All three keys arrive with none of them answered: a client that waited for each
        // answer would stop after the first and this read would time out.
        let keys: Vec<serde_json::Value> = (0..3)
            .map(|_| read_request(&mut stream, &mut dec))
            .collect();
        for (key, text) in keys.iter().zip(["a", "b", "c"]) {
            assert_eq!(key["op"], "key");
            assert_eq!(key["handle"], 7);
            assert_eq!(key["text"], text, "keys arrive in the order they were sent");
        }
        reply_ok(&mut stream, &keys[0], serde_json::json!({"written": 1}));
        let refusal = serde_json::json!({
            "req": keys[1]["req"], "ok": false,
            "error": {"code": "not_owner", "message": "only the owner types"},
        });
        stream
            .write_all(&frame::encode_json(ty::REPLY, 0, &refusal))
            .unwrap();
        reply_ok(&mut stream, &keys[2], serde_json::json!({"written": 1}));
        let ping = read_request(&mut stream, &mut dec);
        assert_eq!(ping["op"], "ping");
        reply_ok(&mut stream, &ping, serde_json::json!({}));
        let _ = read_raw_frame(&mut stream, &mut dec);
    });

    let client = Termd::connect(&Target::socket(scratch.socket()), "ut", Box::new(|| {})).unwrap();
    let (failed_tx, failed_rx) = mpsc::channel::<(&'static str, Error)>();
    for text in ["a", "b", "c"] {
        let failed_tx = failed_tx.clone();
        client
            .send_key(7, &key_named(text), move |err| {
                let _ = failed_tx.send((text, err));
            })
            .unwrap();
    }
    // Answers reach the reader in order, so once the ping's is in, each key's has been
    // handled: the refusal went to its key's callback and the other two called nothing.
    client.ping().unwrap();
    let (text, err) = failed_rx
        .try_recv()
        .expect("the refused key's callback ran");
    assert_eq!(text, "b");
    assert!(err.is_code("not_owner"), "got {err:?}");
    assert!(
        failed_rx.try_recv().is_err(),
        "an accepted key calls nothing"
    );
    drop(client);
    server.join().unwrap();
}

#[test]
fn send_key_waits_for_an_answer_once_the_daemon_is_too_far_behind() {
    let scratch = ScratchDir::new("sendkeycap");
    let listener = UnixListener::bind(scratch.socket()).unwrap();
    let (seen_tx, seen_rx) = mpsc::channel::<usize>();
    let (answer_tx, answer_rx) = mpsc::channel::<()>();
    let server = thread::spawn(move || {
        let (mut stream, mut dec) = accept_and_welcome(&listener);
        // One more than may go unanswered: the last is the one its sender waits on.
        let keys: Vec<serde_json::Value> = (0..=MAX_UNANSWERED_INPUT)
            .map(|_| read_request(&mut stream, &mut dec))
            .collect();
        seen_tx.send(keys.len()).unwrap();
        answer_rx.recv().unwrap();
        for key in &keys {
            reply_ok(&mut stream, key, serde_json::json!({"written": 1}));
        }
        let _ = read_raw_frame(&mut stream, &mut dec);
    });

    let client = Termd::connect(&Target::socket(scratch.socket()), "ut", Box::new(|| {})).unwrap();
    for _ in 0..MAX_UNANSWERED_INPUT {
        client.send_key(7, &key_named("x"), |_| {}).unwrap();
    }
    let handle = client.handle();
    let (done_tx, done_rx) = mpsc::channel::<Result<(), Error>>();
    let sender = thread::spawn(move || {
        let _ = done_tx.send(handle.send_key(7, &key_named("y"), |_| {}));
    });
    // The daemon has all of them, and the last sender is still inside its call: it returns
    // only once the answers (which come in order, so every one before its own) are in.
    assert_eq!(
        seen_rx.recv_timeout(Duration::from_secs(10)).unwrap(),
        MAX_UNANSWERED_INPUT + 1
    );
    assert!(
        matches!(done_rx.try_recv(), Err(mpsc::TryRecvError::Empty)),
        "the key past the limit returned before any answer"
    );
    answer_tx.send(()).unwrap();
    done_rx
        .recv_timeout(Duration::from_secs(10))
        .expect("the waiting key returns once it is answered")
        .unwrap();
    sender.join().unwrap();
    // With every answer in, the next key goes out without a wait again.
    client.send_key(7, &key_named("z"), |_| {}).unwrap();
    drop(client);
    server.join().unwrap();
}

#[test]
fn a_dropped_connection_tells_each_unanswered_key_and_holds_no_lock_doing_it() {
    let scratch = ScratchDir::new("sendkeydrop");
    let listener = UnixListener::bind(scratch.socket()).unwrap();
    let (drop_tx, drop_rx) = mpsc::channel::<()>();
    let server = thread::spawn(move || {
        let (mut stream, mut dec) = accept_and_welcome(&listener);
        for _ in 0..2 {
            let key = read_request(&mut stream, &mut dec);
            assert_eq!(key["op"], "key");
        }
        drop_rx.recv().unwrap();
        // A daemon that is leaving for good: no reconnect follows.
        let bye = WireError::new(code::EXITING, "the namespace is leaving");
        let _ = stream.write_all(&frame::encode_json(ty::ERROR, 0, &bye));
    });

    let client = Termd::connect(&Target::socket(scratch.socket()), "ut", Box::new(|| {})).unwrap();
    let (failed_tx, failed_rx) = mpsc::channel::<bool>();
    for _ in 0..2 {
        let failed_tx = failed_tx.clone();
        let handle = client.handle();
        client
            .send_key(7, &key_named("k"), move |_| {
                // The callback may use the client, so it must run with the connection's
                // state unlocked. `try_lock` says so without waiting on a lock that is held.
                let _ = failed_tx.send(handle.shared.conn.try_lock().is_ok());
            })
            .unwrap();
    }
    drop_tx.send(()).unwrap();
    for _ in 0..2 {
        let unlocked = failed_rx
            .recv_timeout(Duration::from_secs(10))
            .expect("each unanswered key is told the connection dropped");
        assert!(unlocked, "the callback ran under the connection's lock");
    }
    drop(client);
    server.join().unwrap();
}

#[test]
fn a_connection_that_drops_to_reconnect_tells_each_unanswered_key_unlocked() {
    let scratch = ScratchDir::new("sendkeyredial");
    let listener = UnixListener::bind(scratch.socket()).unwrap();
    let (told_tx, told_rx) = mpsc::channel::<()>();
    let server = thread::spawn(move || {
        let (mut stream, mut dec) = accept_and_welcome(&listener);
        for _ in 0..2 {
            assert_eq!(read_request(&mut stream, &mut dec)["op"], "key");
        }
        // Gone without a word: the client takes it for a daemon that restarts, and dials.
        drop(stream);
        // The listener stays until the test has its answers, so the dial finds a socket.
        let _ = told_rx.recv_timeout(Duration::from_secs(20));
    });

    let client = Termd::connect(&Target::socket(scratch.socket()), "ut", Box::new(|| {})).unwrap();
    let (failed_tx, failed_rx) = mpsc::channel::<(bool, bool)>();
    for _ in 0..2 {
        let failed_tx = failed_tx.clone();
        let handle = client.handle();
        client
            .send_key(7, &key_named("k"), move |err| {
                let unlocked = handle.shared.conn.try_lock().is_ok();
                let _ = failed_tx.send((unlocked, matches!(err, Error::Disconnected { .. })));
            })
            .unwrap();
    }
    for _ in 0..2 {
        let (unlocked, disconnected) = failed_rx
            .recv_timeout(Duration::from_secs(10))
            .expect("each unanswered key is told the connection dropped");
        assert!(unlocked, "the callback ran under the connection's lock");
        assert!(disconnected);
    }
    drop(client);
    let _ = told_tx.send(());
    server.join().unwrap();
}

#[test]
fn a_subscribe_granted_after_its_caller_gave_up_is_unsubscribed() {
    let scratch = ScratchDir::new("latesub");
    let listener = UnixListener::bind(scratch.socket()).unwrap();
    let (gave_up_tx, gave_up_rx) = mpsc::channel::<()>();
    let (unsubscribed_tx, unsubscribed_rx) = mpsc::channel::<u64>();
    let server = thread::spawn(move || {
        let (mut stream, mut dec) = accept_and_welcome(&listener);
        let subscribe = read_request(&mut stream, &mut dec);
        assert_eq!(subscribe["op"], "subscribe");
        // Answered only once the client has stopped waiting.
        gave_up_rx.recv().unwrap();
        reply_ok(
            &mut stream,
            &subscribe,
            serde_json::json!({"handle": 5, "role": "attach", "seq": 0, "cols": 80, "rows": 24}),
        );
        let next = read_request(&mut stream, &mut dec);
        assert_eq!(next["op"], "unsubscribe", "got {next}");
        unsubscribed_tx
            .send(next["handle"].as_u64().unwrap())
            .unwrap();
        let _ = read_raw_frame(&mut stream, &mut dec);
    });

    let opts = ConnectOptions {
        request_timeout: Duration::from_millis(80),
        ..ConnectOptions::default()
    };
    let client = Termd::connect_with(
        &Target::socket(scratch.socket()),
        "ut",
        opts,
        Box::new(|| {}),
    )
    .unwrap();
    let err = client
        .subscribe_with(&subscribe_raw("t", Role::Attach))
        .unwrap_err();
    assert!(
        matches!(
            err,
            Error::Timeout {
                op: "subscribe",
                ..
            }
        ),
        "got {err:?}"
    );
    gave_up_tx.send(()).unwrap();
    assert_eq!(
        unsubscribed_rx
            .recv_timeout(Duration::from_secs(10))
            .unwrap(),
        5,
        "the late grant's handle is the one unsubscribed"
    );
    drop(client);
    server.join().unwrap();
}
