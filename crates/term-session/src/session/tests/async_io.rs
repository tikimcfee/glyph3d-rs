//! Unit tests for `AsyncCmdQueue`, `AckQueue`, and the hub async IO workers.

use super::dummy_shared;
use crate::inbox::SessionInbox;
use crate::session::async_io::{
    run_ack_worker, run_async_cmd_worker, AckQueue, AsyncCmd, AsyncCmdQueue,
};
use crate::session::types::TakeRefusal;
use local_sock::sync::Locked;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::thread;
use termd_client::{code, OwnerInfo, TakeOptions};

#[test]
fn async_cmd_queue_coalesces_resize_in_place_and_dedups_repaint_per_handle() {
    let q = AsyncCmdQueue::new();
    let s1 = dummy_shared();
    let s2 = dummy_shared();
    let wake: Arc<dyn Fn() + Send + Sync> = Arc::new(|| {});
    for step in 1..=14u16 {
        q.push(AsyncCmd::Resize {
            handle: 1,
            id: "t1".into(),
            cols: 80 + step,
            rows: 24 + step,
            take_first: step == 1,
            take_opts: if step == 1 {
                TakeOptions {
                    size: Some((80 + step, 24 + step)),
                    if_vacant: true,
                    transient: true,
                    ..TakeOptions::default()
                }
            } else {
                TakeOptions::default()
            },
            shared: Arc::clone(&s1),
            wake: Arc::clone(&wake),
        });
        q.push(AsyncCmd::Repaint {
            handle: 1,
            id: "t1".into(),
            shared: Arc::clone(&s1),
            inbox: None,
        });
    }
    q.push(AsyncCmd::Resize {
        handle: 2,
        id: "t2".into(),
        cols: 100,
        rows: 30,
        take_first: false,
        take_opts: TakeOptions::default(),
        shared: Arc::clone(&s2),
        wake: Arc::clone(&wake),
    });
    q.close();

    let mut popped = Vec::new();
    while let Some(cmd) = q.pop() {
        popped.push(cmd);
    }
    assert_eq!(popped.len(), 3);
    match &popped[0] {
        AsyncCmd::Resize {
            handle: 1,
            cols: 94,
            rows: 38,
            take_first: true,
            take_opts,
            ..
        } => {
            assert!(take_opts.if_vacant);
            assert!(take_opts.transient);
            assert_eq!(
                take_opts.size,
                Some((94, 38)),
                "coalesced resize must keep atomic take_opts.size in sync"
            );
        }
        other => panic!(
            "unexpected popped[0]: {}",
            matches!(other, AsyncCmd::Resize { .. })
        ),
    }
    assert!(matches!(popped[1], AsyncCmd::Repaint { handle: 1, .. }));
    assert!(matches!(
        popped[2],
        AsyncCmd::Resize {
            handle: 2,
            cols: 100,
            rows: 30,
            ..
        }
    ));
}

/// Accumulating IO `AckQueue`: multiple acks for the same handle accumulate exact counts
/// (never deduplicating to 1), preserve handle insertion order, saturate safely, and return
/// `None` once closed.
#[test]
fn ack_queue_accumulates_exact_counts_per_handle() {
    let q = AckQueue::new();
    q.push(4, 1);
    q.push(9, 1);
    q.push(4, 2);
    q.push(5, 0);
    q.push(9, 1);
    assert_eq!(q.take(), Some(vec![(4, 3), (9, 2)]));

    // New batch after flush starts fresh and saturates cleanly.
    q.push(4, u32::MAX);
    q.push(4, 5);
    assert_eq!(q.take(), Some(vec![(4, u32::MAX)]));

    q.push(7, 1);
    q.close();
    q.push(8, 1);
    assert_eq!(q.take(), None, "a closed queue hands out no acks");
}

/// `AsyncCmdQueue` coalesces queued `SetPace` commands per handle to the latest `hz`.
#[test]
fn async_cmd_queue_coalesces_set_pace_per_handle() {
    let q = AsyncCmdQueue::new();
    q.push(AsyncCmd::SetPace {
        handle: 1,
        id: "t1".into(),
        hz: 60,
    });
    q.push(AsyncCmd::SetPace {
        handle: 2,
        id: "t2".into(),
        hz: 120,
    });
    q.push(AsyncCmd::SetPace {
        handle: 1,
        id: "t1".into(),
        hz: 240,
    });
    q.close();
    let mut got = Vec::new();
    while let Some(cmd) = q.pop() {
        if let AsyncCmd::SetPace { handle, hz, .. } = cmd {
            got.push((handle, hz));
        }
    }
    assert_eq!(got, vec![(1, 240), (2, 120)]);
}

/// A request the daemon does not answer holds the hub's command thread, and no IO window ack:
/// the dedicated `"term-session-ack"` thread writes accumulated `FRAME_ACK(handle, count)` while
/// the command thread waits.
#[test]
fn an_ack_does_not_wait_behind_an_unanswered_request() {
    use std::io::{Read, Write};
    use std::os::unix::net::UnixListener;
    use termd_client::frame::{self, ty, FrameDecoder};

    struct Scratch(std::path::PathBuf);
    impl Drop for Scratch {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }
    let scratch = Scratch(std::path::PathBuf::from(format!(
        "/tmp/g3d-ack-{}",
        std::process::id()
    )));
    let dir = &scratch.0;
    let _ = std::fs::remove_dir_all(dir);
    {
        use std::os::unix::fs::DirBuilderExt;
        std::fs::DirBuilder::new().mode(0o700).create(dir).unwrap();
    }
    let sock = dir.join("termd.sock");
    let listener = UnixListener::bind(&sock).unwrap();
    let (seen_tx, seen_rx) = std::sync::mpsc::channel::<(u8, u32, Option<u16>)>();
    let (answer_tx, answer_rx) = std::sync::mpsc::channel::<()>();
    let server = thread::spawn(move || {
        let (mut s, _) = listener.accept().unwrap();
        let mut dec = FrameDecoder::default();
        let mut buf = [0u8; 4096];
        let mut next = |s: &mut std::os::unix::net::UnixStream| loop {
            if let Some(f) = dec.next_frame().unwrap() {
                return Some(f);
            }
            match s.read(&mut buf) {
                Ok(0) | Err(_) => return None,
                Ok(n) => dec.feed(&buf[..n]),
            }
        };
        let _hello = next(&mut s).unwrap();
        let welcome = serde_json::json!({
            "proto": [1, 15], "daemon": "g3d-termd/mock", "engine": "mock",
            "features": ["raw", "cells", "pace"], "max_frame": 16 << 20, "conn": 7
        });
        s.write_all(&frame::encode_json(ty::WELCOME, 0, &welcome))
            .unwrap();
        let mut pending = None;
        while let Some(f) = next(&mut s) {
            let ack = (f.ty == ty::FRAME_ACK)
                .then(|| frame::parse_frame_ack(&f.payload))
                .flatten();
            let _ = seen_tx.send((f.ty, f.stream, ack));
            if f.ty == ty::REQUEST {
                pending = Some(serde_json::from_slice::<serde_json::Value>(&f.payload).unwrap());
            }
            if f.ty == ty::FRAME_ACK {
                answer_rx.recv().unwrap();
                let v = pending.take().unwrap();
                let body = serde_json::json!({"req": v["req"], "ok": true});
                s.write_all(&frame::encode_json(ty::REPLY, 0, &body))
                    .unwrap();
            }
        }
    });

    let termd = termd_client::Termd::connect(
        &termd_client::Target::socket(sock),
        "ack-ut",
        Box::new(|| {}),
    )
    .unwrap();
    let cmds = Arc::new(AsyncCmdQueue::new());
    let acks = Arc::new(AckQueue::new());
    let cmd_thread = {
        let (termd, cmds) = (termd.handle(), Arc::clone(&cmds));
        thread::spawn(move || run_async_cmd_worker(termd, cmds))
    };
    let ack_thread = {
        let (termd, acks) = (termd.handle(), Arc::clone(&acks));
        thread::spawn(move || run_ack_worker(termd, acks))
    };

    // The command thread sends a request and waits for its answer.
    cmds.push(AsyncCmd::Kill { id: "slow".into() });
    let wait = std::time::Duration::from_secs(10);
    assert_eq!(seen_rx.recv_timeout(wait).unwrap().0, ty::REQUEST);
    // An IO window ack of count 3 is written all the same on the separate ack thread.
    acks.push(3, 3);
    assert_eq!(
        seen_rx.recv_timeout(wait).unwrap(),
        (ty::FRAME_ACK, 3, Some(3))
    );

    answer_tx.send(()).unwrap();
    cmds.close();
    acks.close();
    cmd_thread.join().unwrap();
    ack_thread.join().unwrap();
    drop(termd);
    server.join().unwrap();
}

/// A grow repaint (which nobody waits on) and a gap's repaint (whose asker must hear of a
/// failure) queued together are one request, and the failure is still reported.
#[test]
fn a_repaint_merged_into_a_queued_one_keeps_whoever_wants_to_hear_of_a_failure() {
    let shared = dummy_shared();
    let inbox = Arc::new(SessionInbox::new(4096));
    let repaint = |inbox: Option<&Arc<SessionInbox>>| AsyncCmd::Repaint {
        handle: 1,
        id: "t1".into(),
        shared: Arc::clone(&shared),
        inbox: inbox.cloned(),
    };
    for order in [[false, true], [true, false], [true, true]] {
        let q = AsyncCmdQueue::new();
        for wants in order {
            q.push(repaint(wants.then_some(&inbox)));
        }
        q.close();
        let mut popped = Vec::new();
        while let Some(cmd) = q.pop() {
            popped.push(cmd);
        }
        assert!(
            matches!(
                popped.as_slice(),
                [AsyncCmd::Repaint { inbox: Some(_), .. }]
            ),
            "{order:?}: {} request(s), or the asker to tell was lost",
            popped.len()
        );
    }
    let q = AsyncCmdQueue::new();
    q.push(repaint(None));
    q.push(repaint(None));
    q.close();
    assert!(matches!(
        q.pop(),
        Some(AsyncCmd::Repaint { inbox: None, .. })
    ));
    assert!(q.pop().is_none());
}

fn run_async_resize_against_mock_take(
    take_reply: serde_json::Value,
    preset_owner: Option<OwnerInfo>,
) -> (Vec<String>, Vec<TakeRefusal>, Vec<String>) {
    use std::io::{Read, Write};
    use std::os::unix::net::UnixListener;
    use std::sync::atomic::AtomicUsize;
    use termd_client::frame::{self, ty, FrameDecoder};

    static NEXT_TAG: AtomicUsize = AtomicUsize::new(1);
    struct Scratch(std::path::PathBuf);
    impl Drop for Scratch {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }
    let n = NEXT_TAG.fetch_add(1, Ordering::Relaxed);
    let scratch = Scratch(std::path::PathBuf::from(format!(
        "/tmp/g3d-tref-{}-{n}",
        std::process::id()
    )));
    let dir = &scratch.0;
    let _ = std::fs::remove_dir_all(dir);
    {
        use std::os::unix::fs::DirBuilderExt;
        std::fs::DirBuilder::new().mode(0o700).create(dir).unwrap();
    }
    let sock = dir.join("termd.sock");
    let listener = UnixListener::bind(&sock).unwrap();
    let (ops_tx, ops_rx) = std::sync::mpsc::channel::<String>();
    let server = thread::spawn(move || {
        let (mut s, _) = listener.accept().unwrap();
        let mut dec = FrameDecoder::default();
        let mut buf = [0u8; 4096];
        let mut next = |s: &mut std::os::unix::net::UnixStream| loop {
            if let Some(f) = dec.next_frame().unwrap() {
                return Some(f);
            }
            match s.read(&mut buf) {
                Ok(0) | Err(_) => return None,
                Ok(n) => dec.feed(&buf[..n]),
            }
        };
        let _hello = next(&mut s).unwrap();
        let welcome = serde_json::json!({
            "proto": [1, 15], "daemon": "g3d-termd/mock", "engine": "mock",
            "features": ["raw", "cells", "pace", "take_if_vacant", "transient_take"],
            "max_frame": 16 << 20, "conn": 7
        });
        s.write_all(&frame::encode_json(ty::WELCOME, 0, &welcome))
            .unwrap();
        while let Some(f) = next(&mut s) {
            if f.ty != ty::REQUEST {
                continue;
            }
            let v: serde_json::Value = serde_json::from_slice(&f.payload).unwrap();
            let op = v["op"].as_str().unwrap_or("").to_owned();
            let _ = ops_tx.send(op.clone());
            let mut body = if op == "take" {
                take_reply.clone()
            } else {
                serde_json::json!({ "ok": true })
            };
            body["req"] = v["req"].clone();
            s.write_all(&frame::encode_json(ty::REPLY, 0, &body))
                .unwrap();
        }
    });

    let termd = termd_client::Termd::connect(
        &termd_client::Target::socket(sock),
        "take-refusal-ut",
        Box::new(|| {}),
    )
    .unwrap();
    let shared = dummy_shared();
    if let Some(owner) = preset_owner {
        shared.published.locked().meta.owner = Some(owner);
    }
    let cmds = Arc::new(AsyncCmdQueue::new());
    let woken = Arc::new(AtomicBool::new(false));
    let wake: Arc<dyn Fn() + Send + Sync> = {
        let woken = Arc::clone(&woken);
        Arc::new(move || woken.store(true, Ordering::Release))
    };
    let cmd_thread = {
        let (termd, cmds) = (termd.handle(), Arc::clone(&cmds));
        thread::spawn(move || run_async_cmd_worker(termd, cmds))
    };

    cmds.push(AsyncCmd::Resize {
        handle: 1,
        id: "t1".to_owned(),
        cols: 96,
        rows: 30,
        take_first: true,
        take_opts: TakeOptions {
            size: Some((96, 30)),
            if_vacant: true,
            transient: true,
            ..TakeOptions::default()
        },
        shared: Arc::clone(&shared),
        wake,
    });
    let (done_tx, done_rx) = std::sync::mpsc::sync_channel(1);
    cmds.push(AsyncCmd::Barrier { done: done_tx });
    done_rx
        .recv_timeout(std::time::Duration::from_secs(10))
        .expect("async cmd barrier");

    assert!(woken.load(Ordering::Acquire), "refusal must wake session");
    assert!(
        shared.has_news.load(Ordering::Acquire),
        "refusal must set has_news"
    );
    assert_eq!(
        shared.counters.resizes_sent.load(Ordering::Relaxed),
        0,
        "refused take must not send resize"
    );

    let mut guard = shared.published.locked();
    let notices = std::mem::take(&mut guard.pending_notices);
    let refusals = std::mem::take(&mut guard.pending_take_refusals);
    drop(guard);

    cmds.close();
    cmd_thread.join().unwrap();
    drop(termd);
    server.join().unwrap();
    let ops: Vec<String> = ops_rx.try_iter().collect();
    (notices, refusals, ops)
}

#[test]
fn async_resize_take_non_own_role_pushes_take_refusal() {
    let owner = OwnerInfo {
        conn: 42,
        client: "other-stage".to_owned(),
        transient: false,
    };
    let (notices, refusals, ops) = run_async_resize_against_mock_take(
        serde_json::json!({ "ok": true, "role": "attach" }),
        Some(owner.clone()),
    );
    assert_eq!(ops, vec!["take"]);
    assert_eq!(notices, vec!["owned by another viewer"]);
    assert_eq!(
        refusals.len(),
        1,
        "non-Own take reply during AsyncCmd::Resize must push TakeRefusal"
    );
    assert_eq!(refusals[0].code, code::OWNED);
    assert_eq!(refusals[0].owner, Some(owner));
}

#[test]
fn async_resize_take_err_owned_pushes_take_refusal() {
    let (notices, refusals, ops) = run_async_resize_against_mock_take(
        serde_json::json!({
            "ok": false,
            "error": {
                "code": "owned",
                "message": "terminal is owned by peer-stage",
                "owner": { "conn": 9, "client": "peer-stage", "transient": false }
            }
        }),
        None,
    );
    assert_eq!(ops, vec!["take"]);
    assert_eq!(notices, vec!["owned by peer-stage"]);
    assert_eq!(
        refusals.len(),
        1,
        "take_with Err(code::OWNED) during AsyncCmd::Resize must push TakeRefusal"
    );
    assert_eq!(refusals[0].code, code::OWNED);
    assert_eq!(
        refusals[0].owner,
        Some(OwnerInfo {
            conn: 9,
            client: "peer-stage".to_owned(),
            transient: false,
        })
    );
}
