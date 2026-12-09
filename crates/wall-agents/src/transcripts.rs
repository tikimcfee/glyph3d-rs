//! Live transcript follow for Agent Views over the bus's `stream.sock` service
//! `transcript-session/<harness:id>`: the serving host scrubs every record and tails the transcript on kernel
//! file events; this side only reads.
//!
//! One [`TranscriptFollower`] per followed session owns one thread blocked in `read(2)` on its
//! stream (zero timers, zero polling). The window thread drains its [`FollowBatch`] on pump.
//! A bare EOF (a link drop, not the bus's `end`) is resumed exactly at the last `(at, seq)` seen,
//! with the session token, as long as each stream delivered events; one that drops again with
//! none, or a dial that fails (the bus restarting), ends the follower with the reason, and the
//! Agent View re-follows when the session list next restarts follows (as it does when the bus
//! comes back).

use std::io::{BufRead as _, BufReader, Read as _, Write as _};
use std::net::Shutdown;
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};

use agent_wire::{TranscriptStreamFrame, TranscriptStreamStart, TRANSCRIPT_OFFSET_NONE};
use serde::Deserialize;
use termd_client::paths::{check_socket_parent, current_uid, verify_peer_uid};
use wall_core::agent_views::AgentStreamFrame;

/// Largest frame line accepted (the bus bounds events far below this).
const MAX_FRAME: u64 = 16 * 1024 * 1024 + 1;

/// What a follower produced since the last [`TranscriptFollower::take_batch`].
#[derive(Debug, Default)]
pub(crate) struct FollowBatch {
    /// The stream's session and scrubbed events, in order, as Agent View frames.
    pub(crate) frames: Vec<AgentStreamFrame>,
    /// The stream is over (the agent ended, its session changed, or it failed).
    pub(crate) ended: bool,
    /// Why it failed, when it did.
    pub(crate) error: Option<String>,
}

/// Where and what to follow.
#[derive(Clone, Debug)]
pub(crate) struct FollowTarget {
    /// `<bus_dir>/stream.sock` (from `control.sock`'s `hello`).
    pub(crate) stream_socket: PathBuf,
    /// The serving host.
    pub(crate) host: String,
    /// The `stream.sock` service: `transcript-session/<harness:id>`.
    pub(crate) service: String,
    /// Resume strictly after the source line at this byte offset (`-1`: from the start).
    pub(crate) from: i64,
}

struct Shared {
    batch: Mutex<FollowBatch>,
    stopped: AtomicBool,
    sock: Mutex<Option<UnixStream>>,
}

/// A running `transcript-session/<harness:id>` follow. Dropping it (or [`Self::stop`]) closes the stream and
/// joins its thread.
pub(crate) struct TranscriptFollower {
    shared: Arc<Shared>,
    thread: Option<JoinHandle<()>>,
}

impl TranscriptFollower {
    /// Starts following `target`; `wake` runs whenever lines arrive or the stream ends.
    pub(crate) fn start(target: FollowTarget, wake: Arc<dyn Fn() + Send + Sync>) -> Self {
        let shared = Arc::new(Shared {
            batch: Mutex::new(FollowBatch::default()),
            stopped: AtomicBool::new(false),
            sock: Mutex::new(None),
        });
        let t_shared = Arc::clone(&shared);
        let t_wake = Arc::clone(&wake);
        let thread = thread::Builder::new()
            .name("wall-transcript".into())
            .spawn(move || run(&t_shared, &target, t_wake.as_ref()))
            .map_err(|e| {
                let mut b = shared.batch.lock().unwrap_or_else(|p| p.into_inner());
                b.ended = true;
                b.error = Some(format!("could not start a transcript follower: {e}"));
                wake();
            })
            .ok();
        Self { shared, thread }
    }

    /// Takes what arrived since the last call.
    pub(crate) fn take_batch(&self) -> FollowBatch {
        std::mem::take(&mut *self.shared.batch.lock().unwrap_or_else(|p| p.into_inner()))
    }

    /// Closes the stream (or the dial in progress); the thread exits on the resulting EOF.
    pub(crate) fn stop(&self) {
        let slot = self.shared.sock.lock().unwrap_or_else(|p| p.into_inner());
        self.shared.stopped.store(true, Ordering::SeqCst);
        if let Some(s) = slot.as_ref() {
            let _ = s.shutdown(Shutdown::Both);
        }
    }
}

impl Drop for TranscriptFollower {
    fn drop(&mut self) {
        self.stop();
        if let Some(t) = self.thread.take() {
            if t.thread().id() != thread::current().id() {
                let _ = t.join();
            }
        }
    }
}

#[derive(Deserialize)]
struct DialReply {
    #[serde(default)]
    ok: bool,
    #[serde(default)]
    code: String,
    #[serde(default)]
    message: String,
}

/// Where a stream stopped, so a resume starts exactly after it.
struct Cursor {
    at: i64,
    seq: i64,
    token: String,
}

enum Outcome {
    /// The bus closed the stream on purpose (`end`, `session_changed`): done.
    Finished,
    /// A frame said it failed: done, with the reason.
    Failed(String),
    /// Bare EOF or a read error, after `made_progress` frames: worth one resume.
    Dropped { why: String, made_progress: bool },
}

fn run(shared: &Shared, target: &FollowTarget, wake: &(dyn Fn() + Send + Sync)) {
    let mut cursor = Cursor {
        at: target.from,
        seq: TRANSCRIPT_OFFSET_NONE,
        token: String::new(),
    };
    let mut resumed = false;
    let finish = |error: Option<String>| {
        let mut b = shared.batch.lock().unwrap_or_else(|p| p.into_inner());
        b.ended = true;
        b.error = error;
        drop(b);
        wake();
    };
    loop {
        if shared.stopped.load(Ordering::SeqCst) {
            return;
        }
        let outcome = match dial(shared, target, &cursor) {
            Ok(reader) => read_frames(shared, reader, &mut cursor, wake),
            Err(e) => Outcome::Failed(e),
        };
        if shared.stopped.load(Ordering::SeqCst) {
            return;
        }
        match outcome {
            Outcome::Finished => return finish(None),
            Outcome::Failed(e) => return finish(Some(e)),
            Outcome::Dropped { why, made_progress } => {
                // One resume per drop that followed progress; a stream that drops again
                // without delivering anything is over.
                if resumed && !made_progress {
                    return finish(Some(why));
                }
                resumed = true;
            }
        }
    }
}

/// Dials `transcript-session/<harness:id>` resuming at `cursor`. The socket is registered for
/// [`TranscriptFollower::stop`] before anything is written or read, so a stop during a slow dial
/// ends it at once.
fn dial(
    shared: &Shared,
    target: &FollowTarget,
    cursor: &Cursor,
) -> Result<BufReader<UnixStream>, String> {
    let path: &Path = &target.stream_socket;
    let uid = current_uid();
    check_socket_parent(path, uid).map_err(|e| format!("{}: {e}", path.display()))?;
    let mut sock = UnixStream::connect(path).map_err(|e| format!("{}: {e}", path.display()))?;
    {
        let mut slot = shared.sock.lock().unwrap_or_else(|p| p.into_inner());
        if shared.stopped.load(Ordering::SeqCst) {
            return Err("stopped".to_string());
        }
        *slot = Some(sock.try_clone().map_err(|e| e.to_string())?);
    }
    verify_peer_uid(&sock, uid).map_err(|e| format!("{}: {e}", path.display()))?;
    let mut out = serde_json::to_vec(&serde_json::json!({
        "op": "dial",
        "host": target.host,
        "service": target.service,
    }))
    .map_err(|e| e.to_string())?;
    out.push(b'\n');
    let start = TranscriptStreamStart {
        from: cursor.at,
        from_seq: cursor.seq,
        session_token: cursor.token.clone(),
        ..TranscriptStreamStart::default()
    };
    out.extend(serde_json::to_vec(&start).map_err(|e| e.to_string())?);
    out.push(b'\n');
    sock.write_all(&out)
        .map_err(|e| format!("dialing {}: {e}", target.service))?;
    let mut reader = BufReader::new(sock.try_clone().map_err(|e| e.to_string())?);
    let line = read_line(&mut reader)
        .map_err(|e| format!("{} dial reply: {e}", target.service))?
        .ok_or_else(|| format!("{}: the bus closed the dial", target.service))?;
    let reply: DialReply =
        serde_json::from_slice(&line).map_err(|e| format!("{} dial reply: {e}", target.service))?;
    if !reply.ok {
        return Err(format!(
            "{} on {}: {} {}",
            target.service, target.host, reply.code, reply.message
        ));
    }
    Ok(reader)
}

fn read_frames(
    shared: &Shared,
    mut reader: BufReader<UnixStream>,
    cursor: &mut Cursor,
    wake: &(dyn Fn() + Send + Sync),
) -> Outcome {
    let mut made_progress = false;
    loop {
        let line = match read_line(&mut reader) {
            Ok(Some(l)) => l,
            Ok(None) => {
                return Outcome::Dropped {
                    why: "the transcript stream closed".into(),
                    made_progress,
                }
            }
            Err(e) => {
                return Outcome::Dropped {
                    why: e,
                    made_progress,
                }
            }
        };
        let frame: TranscriptStreamFrame = match serde_json::from_slice(&line) {
            Ok(f) => f,
            Err(e) => {
                log::warn!("transcript stream: skipping a frame: {e}");
                continue;
            }
        };
        // Only events are progress: every stream (a resume too) starts with a session frame.
        made_progress |= matches!(frame, TranscriptStreamFrame::Event(_));
        match frame {
            TranscriptStreamFrame::Session(s) => {
                cursor.token = s.session_token;
                push_frame(
                    shared,
                    AgentStreamFrame::Session(crate::projection::transcript_session(&s.session)),
                    wake,
                );
            }
            TranscriptStreamFrame::Event(ev) => {
                if let Some(at) = ev.get("at").and_then(serde_json::Value::as_i64) {
                    let seq = ev
                        .get("seq")
                        .and_then(serde_json::Value::as_i64)
                        .unwrap_or(TRANSCRIPT_OFFSET_NONE);
                    cursor.at = at;
                    cursor.seq = seq;
                }
                let value = serde_json::Value::Object(ev);
                for frame in crate::projection::event_frames([&value], "transcript stream") {
                    push_frame(shared, frame, wake);
                }
            }
            TranscriptStreamFrame::SessionChanged(_) | TranscriptStreamFrame::End(_) => {
                return Outcome::Finished
            }
            TranscriptStreamFrame::Error(e) => {
                return Outcome::Failed(format!("{}: {}", e.code, e.message))
            }
        }
    }
}

fn push_frame(shared: &Shared, frame: AgentStreamFrame, wake: &(dyn Fn() + Send + Sync)) {
    shared
        .batch
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .frames
        .push(frame);
    wake();
}

/// One NDJSON line without its newline; `Ok(None)` on clean EOF (or EOF mid-line).
fn read_line(reader: &mut BufReader<UnixStream>) -> Result<Option<Vec<u8>>, String> {
    let mut buf = Vec::new();
    loop {
        buf.clear();
        let n = reader
            .by_ref()
            .take(MAX_FRAME)
            .read_until(b'\n', &mut buf)
            .map_err(|e| e.to_string())?;
        if n == 0 {
            return Ok(None);
        }
        if buf.last() != Some(&b'\n') {
            if n as u64 >= MAX_FRAME {
                return Err("a transcript frame over 16 MiB".into());
            }
            return Ok(None);
        }
        buf.pop();
        if !buf.iter().all(u8::is_ascii_whitespace) {
            return Ok(Some(buf));
        }
    }
}
