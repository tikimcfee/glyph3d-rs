//! Shared mock-daemon harness and unit tests for `client`.

mod cells;
mod follow;
mod reconnect;
mod requests;
mod restore;

use super::TermdHandle;
use crate::frame::{self, ty, Frame, FrameDecoder};
use crate::msg::{Key, Welcome, PROTO};
use std::io::{Read, Write};
use std::os::unix::fs::DirBuilderExt;
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::PathBuf;
use std::sync::atomic::Ordering;
use std::thread;
use std::time::{Duration, Instant};

impl TermdHandle {
    /// Adjusts the per-request reply timeout for subsequent calls.
    pub(crate) fn set_request_timeout(&self, timeout: Duration) {
        let millis = u64::try_from(timeout.as_millis())
            .unwrap_or(u64::MAX)
            .max(1);
        self.shared
            .request_timeout_ms
            .store(millis, Ordering::Relaxed);
    }
}

struct ScratchDir(PathBuf);

impl ScratchDir {
    fn new(tag: &str) -> Self {
        let path = PathBuf::from(format!("/tmp/g3d-ut-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&path);
        std::fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(&path)
            .unwrap();
        Self(path)
    }

    fn socket(&self) -> PathBuf {
        self.0.join("termd-mock.sock")
    }
}

impl Drop for ScratchDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn mock_welcome(instance: &str, generation: u64, max_frame: u64) -> Welcome {
    Welcome {
        proto: PROTO,
        daemon: "g3d-termd/mock".into(),
        engine: "mock-vt".into(),
        ns: Some("mock".into()),
        pid: Some(std::process::id()),
        features: vec![
            "raw".into(),
            "view".into(),
            "status".into(),
            "key".into(),
            "paste".into(),
            "option_as_alt".into(),
            "mouse".into(),
            "paste_stream".into(),
            "take_if_vacant".into(),
            "release".into(),
            "transient_take".into(),
            "lease_recall".into(),
            "viewport".into(),
            "sync".into(),
            "owner_meta".into(),
            "writer_meta".into(),
            "state_table".into(),
            "suspend".into(),
            "terminals_follow".into(),
        ],
        max_frame,
        instance: Some(instance.into()),
        generation: Some(generation),
        holder: None,
        conn: Some(1),
    }
}

fn cells_welcome(instance: &str, generation: u64) -> Welcome {
    let mut w = mock_welcome(instance, generation, 16 << 20);
    w.features.push("cells".into());
    w.features.push("pace".into());
    w
}

fn read_raw_frame(sock: &mut UnixStream, dec: &mut FrameDecoder) -> Option<Frame> {
    let mut buf = [0u8; 4096];
    loop {
        if let Some(f) = dec.next_frame().unwrap() {
            return Some(f);
        }
        match sock.read(&mut buf) {
            Ok(0) => return None,
            Ok(n) => dec.feed(&buf[..n]),
            Err(_) => return None,
        }
    }
}

fn reply_subscribe(stream: &mut UnixStream, req: &serde_json::Value, handle: u32) {
    stream
        .write_all(&frame::encode_json(
            ty::REPLY,
            0,
            &serde_json::json!({
                "req": req["req"], "ok": true, "handle": handle, "role": "attach",
                "seq": 0, "cols": 4, "rows": 2
            }),
        ))
        .unwrap();
}

fn key_named(text: &str) -> Key {
    Key {
        key: text.to_owned(),
        text: text.to_owned(),
        ..Key::default()
    }
}

/// Answers the handshake, then hands back the stream and its decoder.
fn accept_and_welcome(listener: &UnixListener) -> (UnixStream, FrameDecoder) {
    let (mut stream, _) = listener.accept().unwrap();
    stream
        .set_read_timeout(Some(Duration::from_secs(10)))
        .unwrap();
    let mut dec = FrameDecoder::default();
    let _ = read_raw_frame(&mut stream, &mut dec).unwrap();
    stream
        .write_all(&frame::encode_json(
            ty::WELCOME,
            0,
            &mock_welcome("inst-1", 1, 16 << 20),
        ))
        .unwrap();
    (stream, dec)
}

/// Mock daemon handshake: reads `HELLO`, sends `WELCOME` built from `welcome`.
fn mock_accept(listener: &UnixListener, welcome: &Welcome) -> (UnixStream, FrameDecoder) {
    let (mut s, _) = listener.accept().unwrap();
    let mut dec = FrameDecoder::default();
    let _ = read_raw_frame(&mut s, &mut dec).unwrap();
    s.write_all(&frame::encode_json(ty::WELCOME, 0, welcome))
        .unwrap();
    (s, dec)
}

fn read_request(s: &mut UnixStream, dec: &mut FrameDecoder) -> serde_json::Value {
    let f = read_raw_frame(s, dec).expect("request frame");
    serde_json::from_slice(&f.payload).unwrap()
}

fn reply_ok(s: &mut UnixStream, req: &serde_json::Value, extra: serde_json::Value) {
    let mut body = serde_json::json!({ "req": req["req"], "ok": true });
    if let (Some(body), Some(extra)) = (body.as_object_mut(), extra.as_object()) {
        body.extend(extra.clone());
    }
    s.write_all(&frame::encode_json(ty::REPLY, 0, &body))
        .unwrap();
}

fn leaving_daemon(
    listener: UnixListener,
    requests: usize,
    script: impl FnOnce(&mut UnixStream) + Send + 'static,
) -> thread::JoinHandle<(serde_json::Value, usize)> {
    thread::spawn(move || {
        let (mut stream, _) = listener.accept().unwrap();
        let mut dec = FrameDecoder::default();
        let hello_frame = read_raw_frame(&mut stream, &mut dec).unwrap();
        assert_eq!(hello_frame.ty, ty::HELLO);
        let hello: serde_json::Value = serde_json::from_slice(&hello_frame.payload).unwrap();
        stream
            .write_all(&frame::encode_json(
                ty::WELCOME,
                0,
                &mock_welcome("inst-1", 1, 16 << 20),
            ))
            .unwrap();
        for _ in 0..requests {
            let request = read_raw_frame(&mut stream, &mut dec).unwrap();
            let body: serde_json::Value = serde_json::from_slice(&request.payload).unwrap();
            let reply = match body["op"].as_str() {
                Some("subscribe") => serde_json::json!({
                    "req": body["req"], "ok": true, "handle": 4, "role": "own",
                    "seq": 0, "cols": 80, "rows": 24
                }),
                Some("status_follow") => serde_json::json!({
                    "req": body["req"], "ok": true, "interval_ms": 500
                }),
                _ => serde_json::json!({"req": body["req"], "ok": true}),
            };
            stream
                .write_all(&frame::encode_json(ty::REPLY, 0, &reply))
                .unwrap();
        }
        script(&mut stream);
        drop(stream);

        listener.set_nonblocking(true).unwrap();
        let until = Instant::now() + Duration::from_millis(250);
        let mut reconnects = 0;
        let mut held = Vec::new();
        while Instant::now() < until {
            match listener.accept() {
                Ok((conn, _)) => {
                    reconnects += 1;
                    held.push(conn);
                }
                Err(_) => thread::yield_now(),
            }
        }
        drop(held);
        (hello, reconnects)
    })
}
