//! UI-free split-stream `(ctrl_fd, data_fd)` transport primitives shared across
//! `RemoteMediaProvider`, `RemoteSceneBridge`, `DeskAudioClient`, and `g3d-desk`.
//!
//! Provides:
//! - Generic length-prefixed JSON control framing (`[len: u32 LE][json <= max_bytes]`) with
//!   `EINTR`-safe reads (`write_json_ctrl`, `read_json_ctrl`, `read_exact_eintr`).
//! - [`SplitStreamCtl`]: race-safe `(ctrl_fd, data_fd)` lifecycle handle whose mutex is NEVER
//!   held across blocking syscalls so UI-thread `Drop` is always O(1) and deadlock-free.
//! - [`PriorityCtrlQueue`] & [`BoundedQueue`]: non-blocking bounded outbound channels for
//!   dedicated background writer threads.
//! - [`spawn_ctrl_writer`]: canonical `ctrl_fd` writer thread loop with immediate full-stream
//!   teardown on write timeout/error so `[len][json]` framing is never torn.

use std::collections::VecDeque;
use std::io::{self, Read, Write};
use std::marker::PhantomData;
use std::net::Shutdown;
use std::os::fd::RawFd;
use std::os::unix::net::UnixStream;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::thread;

use serde::de::DeserializeOwned;
use serde::Serialize;

/// Read exact bytes into `buf`, retrying `EINTR` transparently.
///
/// # Errors
/// Returns `UnexpectedEof` if the stream closes before `buf` is filled, or any non-`EINTR` I/O
/// error.
pub fn read_exact_eintr<R: Read>(reader: &mut R, mut buf: &mut [u8]) -> io::Result<()> {
    while !buf.is_empty() {
        match reader.read(buf) {
            Ok(0) => {
                return Err(io::Error::new(
                    io::ErrorKind::UnexpectedEof,
                    "stream closed before frame completed",
                ));
            }
            Ok(n) => buf = &mut buf[n..],
            Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
            Err(e) => return Err(e),
        }
    }
    Ok(())
}

/// Write one length-prefixed pre-encoded JSON control payload (`[len: u32 LE][json]`)
/// capped at `max_bytes`.
///
/// # Errors
/// Returns `InvalidInput` if `json` exceeds `max_bytes`, or any underlying I/O error.
pub fn write_framed_ctrl_bytes<W: Write>(
    writer: &mut W,
    json: &[u8],
    max_bytes: usize,
) -> io::Result<()> {
    if json.len() > max_bytes {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("ctrl msg {} exceeds {max_bytes} B", json.len()),
        ));
    }
    writer.write_all(&(json.len() as u32).to_le_bytes())?;
    writer.write_all(json)?;
    writer.flush()
}

/// Read one length-prefixed control payload (`[len: u32 LE][json]`) capped at `max_bytes`.
///
/// # Errors
/// Returns `UnexpectedEof` on clean close, `InvalidData` on invalid length, or any I/O error.
pub fn read_framed_ctrl_bytes<R: Read>(reader: &mut R, max_bytes: usize) -> io::Result<Vec<u8>> {
    let mut len_buf = [0u8; 4];
    read_exact_eintr(reader, &mut len_buf)?;
    let len = u32::from_le_bytes(len_buf) as usize;
    if len == 0 || len > max_bytes {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!("invalid ctrl msg length {len}"),
        ));
    }
    let mut buf = vec![0u8; len];
    read_exact_eintr(reader, &mut buf)?;
    Ok(buf)
}

/// Write one length-prefixed JSON control message (`[len: u32 LE][json]`) capped at `max_bytes`.
///
/// # Errors
/// Returns `InvalidInput` if serialization fails or exceeds `max_bytes`, or any underlying I/O
/// error.
pub fn write_json_ctrl<W: Write, T: Serialize>(
    writer: &mut W,
    msg: &T,
    max_bytes: usize,
) -> io::Result<()> {
    let json = serde_json::to_vec(msg)
        .map_err(|e| io::Error::new(io::ErrorKind::InvalidInput, format!("encode ctrl: {e}")))?;
    write_framed_ctrl_bytes(writer, &json, max_bytes)
}

/// Read one length-prefixed JSON control message (`[len: u32 LE][json]`) capped at `max_bytes`.
///
/// # Errors
/// Returns `UnexpectedEof` on clean close, `InvalidData` on invalid length or JSON, or any I/O
/// error.
pub fn read_json_ctrl<R: Read, T: DeserializeOwned>(
    reader: &mut R,
    max_bytes: usize,
) -> io::Result<T> {
    let buf = read_framed_ctrl_bytes(reader, max_bytes)?;
    serde_json::from_slice(&buf)
        .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, format!("bad ctrl JSON: {e}")))
}

/// Race-safe lifecycle controller for a split `(ctrl_fd, data_fd)` stream pair.
///
/// The internal mutex is locked ONLY to install cloned control handles or call
/// `shutdown(Shutdown::Both)` — never across blocking I/O — so `Drop` on a UI thread is always
/// O(1) and deadlock-free even while a background dial or socket read is blocked.
#[derive(Default)]
pub struct SplitStreamCtl {
    pair: Mutex<Option<(UnixStream, UnixStream)>>,
    shutdown: AtomicBool,
    closed: AtomicBool,
}

impl SplitStreamCtl {
    /// Create a fresh controller in the `Dialing` state.
    #[must_use]
    pub fn new() -> Arc<Self> {
        Arc::new(Self::default())
    }

    /// Install the connected `(ctrl_fd, data_fd)` handles.
    ///
    /// Returns `false` (and immediately calls `Shutdown::Both` on both handles) if
    /// [`Self::request_shutdown`] was already called while dialing.
    #[must_use]
    pub fn install_pair(&self, ctrl: UnixStream, data: UnixStream) -> bool {
        let mut guard = self.pair.lock().unwrap_or_else(|e| e.into_inner());
        if self.shutdown.load(Ordering::Acquire) {
            let _ = ctrl.shutdown(Shutdown::Both);
            let _ = data.shutdown(Shutdown::Both);
            return false;
        }
        *guard = Some((ctrl, data));
        true
    }

    /// Whether shutdown has been requested (typically from `Drop`).
    #[must_use]
    pub fn is_shutdown(&self) -> bool {
        self.shutdown.load(Ordering::Acquire)
    }

    /// Whether the remote peer or transport has terminated.
    #[must_use]
    pub fn is_closed(&self) -> bool {
        self.closed.load(Ordering::Acquire)
    }

    /// Mark the session closed (`Release` ordering).
    pub fn mark_closed(&self) {
        self.closed.store(true, Ordering::Release);
    }

    /// Shut down only the data socket (`Shutdown::Both`), waking any blocked data reader/writer
    /// without discarding unread control frames still buffered on `ctrl_fd`.
    pub fn shutdown_data(&self) {
        let guard = self.pair.lock().unwrap_or_else(|e| e.into_inner());
        if let Some((_, data)) = guard.as_ref() {
            let _ = data.shutdown(Shutdown::Both);
        }
    }

    /// Shut down both installed sockets (`Shutdown::Both`), waking any blocked readers/writers.
    pub fn shutdown_both(&self) {
        let guard = self.pair.lock().unwrap_or_else(|e| e.into_inner());
        if let Some((ctrl, data)) = guard.as_ref() {
            let _ = ctrl.shutdown(Shutdown::Both);
            let _ = data.shutdown(Shutdown::Both);
        }
    }

    /// Mark the session closed and shut down both sockets.
    pub fn mark_closed_and_shutdown(&self) {
        self.mark_closed();
        self.shutdown_both();
    }

    /// Request immediate non-blocking teardown (safe to invoke from UI-thread `Drop`).
    pub fn request_shutdown(&self) {
        self.shutdown.store(true, Ordering::Release);
        self.shutdown_both();
    }
}

struct BoundedQueueState<T> {
    items: VecDeque<T>,
    closed: bool,
}

/// Bounded non-blocking FIFO queue that drops the oldest item on overflow, drained by one
/// background writer thread.
pub struct BoundedQueue<T> {
    cap: usize,
    state: Mutex<BoundedQueueState<T>>,
    ready: Condvar,
}

impl<T> BoundedQueue<T> {
    /// Create a bounded queue with capacity `cap` (clamped to `>= 1`).
    #[must_use]
    pub fn new(cap: usize) -> Self {
        Self {
            cap: cap.max(1),
            state: Mutex::new(BoundedQueueState {
                items: VecDeque::new(),
                closed: false,
            }),
            ready: Condvar::new(),
        }
    }

    /// Push one item non-blockingly, evicting the oldest queued item if at capacity.
    /// Returns `false` if the queue is already closed.
    pub fn push(&self, item: T) -> bool {
        let mut q = self.state.lock().unwrap_or_else(|e| e.into_inner());
        if q.closed {
            return false;
        }
        if q.items.len() >= self.cap {
            q.items.pop_front();
        }
        q.items.push_back(item);
        self.ready.notify_one();
        true
    }

    /// Close the queue and wake any blocked consumer.
    pub fn close(&self) {
        let mut q = self.state.lock().unwrap_or_else(|e| e.into_inner());
        q.closed = true;
        self.ready.notify_all();
    }

    /// Block until the next item arrives or the queue closes.
    pub fn pop(&self) -> Option<T> {
        let mut q = self.state.lock().unwrap_or_else(|e| e.into_inner());
        loop {
            if let Some(item) = q.items.pop_front() {
                return Some(item);
            }
            if q.closed {
                return None;
            }
            q = self.ready.wait(q).unwrap_or_else(|e| e.into_inner());
        }
    }
}

/// Queue-routing and coalescing policy for [`PriorityCtrlQueue`].
pub trait CtrlQueuePolicy<M>: Send + Sync + 'static {
    /// Whether `msg` represents the terminal `Close` sentinel.
    fn is_close(msg: &M) -> bool;

    /// Construct the terminal `Close` sentinel emitted after queued control/input drain.
    fn close_msg() -> M;

    /// Enqueue a non-`Close` message into either `control` (higher priority) or `input`
    /// (lower priority), applying caller-specific coalescing and overflow eviction rules.
    fn enqueue(control: &mut VecDeque<M>, input: &mut VecDeque<M>, msg: M);

    /// Encode one control message to JSON bytes. Override with a non-generic codec method
    /// (such as `PairedControlMsg::to_json_vec`) so downstream crates do not monomorphize
    /// `serde_json::to_vec::<M>` into their own codegen units.
    fn encode_json(msg: &M) -> serde_json::Result<Vec<u8>>
    where
        M: Serialize,
    {
        serde_json::to_vec(msg)
    }
}

struct PriorityCtrlQueueState<M> {
    control: VecDeque<M>,
    input: VecDeque<M>,
    close_requested: bool,
    closed: bool,
}

/// Bounded non-blocking two-lane (`control` > `input` > trailing `Close`) outbound queue drained
/// by a dedicated `ctrl_fd` writer thread.
pub struct PriorityCtrlQueue<M, P: CtrlQueuePolicy<M>> {
    state: Mutex<PriorityCtrlQueueState<M>>,
    ready: Condvar,
    _policy: PhantomData<fn() -> P>,
}

impl<M, P: CtrlQueuePolicy<M>> Default for PriorityCtrlQueue<M, P> {
    fn default() -> Self {
        Self::new()
    }
}

impl<M, P: CtrlQueuePolicy<M>> PriorityCtrlQueue<M, P> {
    /// Create a fresh empty priority control queue.
    #[must_use]
    pub fn new() -> Self {
        Self {
            state: Mutex::new(PriorityCtrlQueueState {
                control: VecDeque::new(),
                input: VecDeque::new(),
                close_requested: false,
                closed: false,
            }),
            ready: Condvar::new(),
            _policy: PhantomData,
        }
    }

    /// Push one message non-blockingly under policy `P`.
    /// Returns `false` if `Close` was already requested or the queue is closed.
    pub fn push(&self, msg: M) -> bool {
        let mut q = self.state.lock().unwrap_or_else(|e| e.into_inner());
        if q.closed || q.close_requested {
            return false;
        }
        if P::is_close(&msg) {
            q.close_requested = true;
        } else {
            let state = &mut *q;
            P::enqueue(&mut state.control, &mut state.input, msg);
        }
        self.ready.notify_one();
        true
    }

    /// Close the queue immediately and wake any waiting writer thread.
    pub fn close(&self) {
        let mut q = self.state.lock().unwrap_or_else(|e| e.into_inner());
        q.closed = true;
        self.ready.notify_all();
    }

    /// Block until the next prioritized message (`control` -> `input` -> `Close`) is available,
    /// returning `None` once closed.
    pub fn pop(&self) -> Option<M> {
        let mut q = self.state.lock().unwrap_or_else(|e| e.into_inner());
        loop {
            if let Some(msg) = q.control.pop_front() {
                return Some(msg);
            }
            if let Some(msg) = q.input.pop_front() {
                return Some(msg);
            }
            if q.close_requested {
                q.close_requested = false;
                q.closed = true;
                return Some(P::close_msg());
            }
            if q.closed {
                return None;
            }
            q = self.ready.wait(q).unwrap_or_else(|e| e.into_inner());
        }
    }
}

/// Configuration for [`spawn_ctrl_writer`].
pub struct CtrlWriterConfig {
    pub thread_name: String,
    pub log_tag: &'static str,
    pub max_msg_bytes: usize,
}

/// Spawn the canonical dedicated `ctrl_fd` writer thread for a [`PriorityCtrlQueue`].
///
/// Any write error or timeout immediately marks `ctl` closed, closes `queue`, invokes
/// `on_error()`, shuts down the write half of `ctrl_fd` plus `data_fd` (`Shutdown::Write` +
/// [`SplitStreamCtl::shutdown_data`], preserving any already-buffered inbound control frames such
/// as `Close { reason }` for a `ctrl_fd` reader to drain), and calls `wake()` so `[len][json]`
/// framing is never torn and peers observe a clean disconnect.
#[must_use]
pub fn spawn_ctrl_writer<M, P, E>(
    cfg: CtrlWriterConfig,
    mut ctrl_writer: UnixStream,
    queue: Arc<PriorityCtrlQueue<M, P>>,
    ctl: Arc<SplitStreamCtl>,
    on_error: E,
    wake: Arc<dyn Fn() + Send + Sync>,
) -> Option<thread::JoinHandle<()>>
where
    M: Serialize + Send + 'static,
    P: CtrlQueuePolicy<M>,
    E: Fn() + Send + 'static,
{
    thread::Builder::new()
        .name(cfg.thread_name)
        .spawn(move || {
            while let Some(msg) = queue.pop() {
                if ctl.is_shutdown() {
                    break;
                }
                let is_close = P::is_close(&msg);
                let write_res = P::encode_json(&msg)
                    .map_err(|e| {
                        io::Error::new(io::ErrorKind::InvalidInput, format!("encode ctrl: {e}"))
                    })
                    .and_then(|json| {
                        write_framed_ctrl_bytes(&mut ctrl_writer, &json, cfg.max_msg_bytes)
                    });
                if let Err(err) = write_res {
                    if !is_close && !ctl.is_shutdown() {
                        log::warn!("{}: ctrl_fd write failed: {err}", cfg.log_tag);
                        ctl.mark_closed();
                        queue.close();
                        on_error();
                        let _ = ctrl_writer.shutdown(Shutdown::Write);
                        ctl.shutdown_data();
                        wake();
                    }
                    break;
                }
                if is_close {
                    let _ = ctrl_writer.shutdown(Shutdown::Write);
                    break;
                }
            }
        })
        .ok()
}

/// Readiness outcome from [`poll_fd_or_wake`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PollReady {
    /// Primary socket FD is readable, hung up, or errored.
    pub data_ready: bool,
    /// Wake self-pipe FD is readable.
    pub wake_ready: bool,
}

/// Block in `poll(2)` until either `data_fd` or `wake_fd` becomes readable (zero timers,
/// transparently retrying `EINTR`).
///
/// # Errors
/// Returns an OS error if `poll(2)` fails with a non-`EINTR` errno.
pub fn poll_fd_or_wake(data_fd: RawFd, wake_fd: RawFd) -> io::Result<PollReady> {
    poll_fd_or_wake_timeout(data_fd, wake_fd, None)
}

/// Block in `poll(2)` until `data_fd` or `wake_fd` becomes readable, or until `timeout` elapses
/// (`None` waits indefinitely; `EINTR` retries against the original deadline).
///
/// # Errors
/// Returns an OS error if `poll(2)` fails with a non-`EINTR` errno.
pub fn poll_fd_or_wake_timeout(
    data_fd: RawFd,
    wake_fd: RawFd,
    timeout: Option<std::time::Duration>,
) -> io::Result<PollReady> {
    let deadline = timeout.map(|d| std::time::Instant::now() + d);
    let mut fds = [
        libc::pollfd {
            fd: data_fd,
            events: libc::POLLIN,
            revents: 0,
        },
        libc::pollfd {
            fd: wake_fd,
            events: libc::POLLIN,
            revents: 0,
        },
    ];
    loop {
        let timeout_ms: libc::c_int = match deadline {
            None => -1,
            Some(dl) => {
                let rem = dl.saturating_duration_since(std::time::Instant::now());
                if rem.is_zero() {
                    0
                } else {
                    rem.as_millis().clamp(1, i32::MAX as u128) as libc::c_int
                }
            }
        };
        // SAFETY: `fds` is a valid 2-element `pollfd` array with live descriptors.
        let rc = unsafe { libc::poll(fds.as_mut_ptr(), 2, timeout_ms) };
        if rc < 0 {
            let err = io::Error::last_os_error();
            if err.kind() == io::ErrorKind::Interrupted {
                continue;
            }
            return Err(err);
        }
        if rc == 0 {
            return Ok(PollReady {
                data_ready: false,
                wake_ready: false,
            });
        }
        let mask = libc::POLLIN | libc::POLLHUP | libc::POLLERR | libc::POLLNVAL;
        return Ok(PollReady {
            data_ready: (fds[0].revents & mask) != 0,
            wake_ready: (fds[1].revents & mask) != 0,
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde::{Deserialize, Serialize};

    #[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
    enum TestMsg {
        Ctrl(u32),
        Move(i32),
        Key(u32),
        Close,
    }

    struct TestPolicy;
    impl CtrlQueuePolicy<TestMsg> for TestPolicy {
        fn is_close(msg: &TestMsg) -> bool {
            matches!(msg, TestMsg::Close)
        }
        fn close_msg() -> TestMsg {
            TestMsg::Close
        }
        fn enqueue(control: &mut VecDeque<TestMsg>, input: &mut VecDeque<TestMsg>, msg: TestMsg) {
            match msg {
                TestMsg::Ctrl(_) => control.push_back(msg),
                TestMsg::Move(x) => {
                    if matches!(input.back(), Some(TestMsg::Move(_))) {
                        *input.back_mut().expect("non-empty") = TestMsg::Move(x);
                    } else {
                        input.push_back(TestMsg::Move(x));
                    }
                }
                TestMsg::Key(_) => input.push_back(msg),
                TestMsg::Close => {}
            }
        }
    }

    #[test]
    fn json_ctrl_roundtrip_and_oversize_rejected() {
        let mut buf = Vec::new();
        write_json_ctrl(&mut buf, &TestMsg::Ctrl(42), 1024).expect("write");
        let got: TestMsg = read_json_ctrl(&mut buf.as_slice(), 1024).expect("read");
        assert_eq!(got, TestMsg::Ctrl(42));

        let mut small = Vec::new();
        assert!(write_json_ctrl(&mut small, &TestMsg::Ctrl(42), 4).is_err());
        assert!(read_json_ctrl::<_, TestMsg>(&mut buf.as_slice(), 4).is_err());
    }

    #[test]
    fn priority_ctrl_queue_prioritizes_control_coalesces_moves_and_drains_before_close() {
        let q: PriorityCtrlQueue<TestMsg, TestPolicy> = PriorityCtrlQueue::new();
        assert!(q.push(TestMsg::Move(1)));
        assert!(q.push(TestMsg::Move(2)));
        assert!(q.push(TestMsg::Key(9)));
        assert!(q.push(TestMsg::Ctrl(7)));
        assert!(q.push(TestMsg::Close));
        assert!(!q.push(TestMsg::Ctrl(8)));

        assert_eq!(q.pop(), Some(TestMsg::Ctrl(7)));
        assert_eq!(q.pop(), Some(TestMsg::Move(2)));
        assert_eq!(q.pop(), Some(TestMsg::Key(9)));
        assert_eq!(q.pop(), Some(TestMsg::Close));
        assert_eq!(q.pop(), None);
    }

    #[test]
    fn split_stream_ctl_rejects_install_after_shutdown_request() {
        let ctl = SplitStreamCtl::new();
        ctl.request_shutdown();
        let (a, _a_peer) = UnixStream::pair().expect("pair a");
        let (b, _b_peer) = UnixStream::pair().expect("pair b");
        assert!(!ctl.install_pair(a, b));
        assert!(ctl.is_shutdown());
    }
}
