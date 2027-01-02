//! Guest `vsock` (:5001) <-> Stage Unix-socket relay for `glyph-port::remote` v2 streams.
//!
//! Each guest toplevel opens an `AF_VSOCK` stream on [`glyph_appbox_ctl::REMOTE_STREAM_VSOCK_PORT`].
//! For every accepted stream, [`VsockRemoteRelay`] binds a private one-shot Unix socket under
//! `/tmp/glyph-stage-uid-<uid>/abx-<pid>-<seq>.sock` (enforcing macOS's 104-byte `sun_path` cap),
//! sends `ControlCommand::ConnectRemoteStream` to Stage's ControlPort, verifies Stage's peer UID
//! on accept, immediately unlinks the socket path, and splices bytes bidirectionally until EOF.

use std::fs;
use std::io::{self, Read, Write};
use std::net::Shutdown;
use std::os::fd::AsRawFd;
use std::os::unix::fs::PermissionsExt;
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use glyph_appbox_ctl::REMOTE_STREAM_VSOCK_PORT;
use glyph_port::ControlCommand;
use glyph_vz_bridge::{VzVm, VzVsockStream};

const SPLICE_BUF_BYTES: usize = 64 * 1024;
const DEFAULT_ACCEPT_TIMEOUT: Duration = Duration::from_secs(10);
/// Maximum concurrent relayed guest streams so a buggy/malicious guest cannot trigger EMFILE.
pub const MAX_RELAY_SESSIONS: usize = 64;

static NEXT_RELAY_SEQ: AtomicU64 = AtomicU64::new(1);

/// Thin I/O seam for asking Stage to attach a remote stream Unix socket.
pub trait StageNotifier: Send + Sync {
    fn connect_remote_stream(&self, addr: &str, title: Option<String>) -> Result<(), String>;
}

/// Production [`StageNotifier`] sending `ControlCommand::ConnectRemoteStream` over Stage's
/// ControlPort socket.
#[derive(Clone, Debug)]
pub struct ControlPortNotifier {
    control_socket: PathBuf,
}

impl ControlPortNotifier {
    #[must_use]
    pub fn new(control_socket: PathBuf) -> Self {
        Self { control_socket }
    }
}

impl StageNotifier for ControlPortNotifier {
    fn connect_remote_stream(&self, addr: &str, title: Option<String>) -> Result<(), String> {
        glyph_port::client::send_one_request(
            &self.control_socket,
            ControlCommand::ConnectRemoteStream {
                addr: addr.to_owned(),
                title,
            },
        )
        .map(|_| ())
    }
}

/// Bidirectional stream capability required by [`relay_stream_to_stage`].
pub trait SpliceEndpoint: Read + Write + Clone + Send + Sync + 'static {
    fn half_close_write(&self);
    fn force_close(&self) {
        self.half_close_write();
    }
}

impl SpliceEndpoint for VzVsockStream {
    fn half_close_write(&self) {
        let _ = self.shutdown_write();
    }

    fn force_close(&self) {
        let _ = self.shutdown_both();
    }
}

/// Summary counters recorded when a relay session finishes.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct RelayStats {
    pub guest_to_stage_bytes: u64,
    pub stage_to_guest_bytes: u64,
}

/// Running bidirectional relay session bridging one guest stream into Stage.
pub struct RelaySession {
    socket_path: PathBuf,
    stats: Arc<Mutex<RelayStats>>,
    finished: Arc<AtomicBool>,
    active_counter: Option<Arc<AtomicU64>>,
    close_endpoints: Arc<dyn Fn() + Send + Sync>,
    join_guest_to_stage: Option<JoinHandle<()>>,
    join_stage_to_guest: Option<JoinHandle<()>>,
}

fn mark_session_finished(finished: &AtomicBool, active_counter: Option<&AtomicU64>) {
    if !finished.swap(true, Ordering::AcqRel) {
        if let Some(counter) = active_counter {
            counter.fetch_sub(1, Ordering::AcqRel);
        }
    }
}

impl RelaySession {
    /// Short Unix socket path that was announced to Stage (unlinked immediately after accept).
    #[must_use]
    pub fn socket_path(&self) -> &Path {
        &self.socket_path
    }

    /// Whether both splice directions have finished.
    #[must_use]
    pub fn is_finished(&self) -> bool {
        self.finished.load(Ordering::Acquire)
    }

    /// Force-close both underlying stream endpoints (`SHUT_RDWR`) so blocked splice reads exit.
    pub fn force_close(&self) {
        (self.close_endpoints)();
    }

    /// Block until both splice halves finish and return byte counters.
    pub fn join(mut self) -> RelayStats {
        if let Some(h) = self.join_guest_to_stage.take() {
            let _ = h.join();
        }
        if let Some(h) = self.join_stage_to_guest.take() {
            let _ = h.join();
        }
        mark_session_finished(&self.finished, self.active_counter.as_deref());
        *self
            .stats
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }
}

impl Drop for RelaySession {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.socket_path);
        if let Some(h) = self.join_guest_to_stage.take() {
            let _ = h.join();
        }
        if let Some(h) = self.join_stage_to_guest.take() {
            let _ = h.join();
        }
        mark_session_finished(&self.finished, self.active_counter.as_deref());
    }
}

struct SocketPathGuard {
    path: PathBuf,
    armed: bool,
}

impl SocketPathGuard {
    fn new(path: PathBuf) -> Self {
        Self { path, armed: true }
    }

    fn unlink_now(&mut self) {
        if self.armed {
            let _ = fs::remove_file(&self.path);
            self.armed = false;
        }
    }
}

impl Drop for SocketPathGuard {
    fn drop(&mut self) {
        self.unlink_now();
    }
}

/// Allocate a short one-shot relay socket path under `runtime_dir` strictly inside `sun_path`.
pub fn allocate_short_relay_socket(runtime_dir: &Path) -> Result<PathBuf, String> {
    let seq = NEXT_RELAY_SEQ.fetch_add(1, Ordering::Relaxed);
    let pid = std::process::id();
    let path = runtime_dir.join(format!("abx-{pid}-{seq}.sock"));
    #[cfg(unix)]
    local_sock::check_socket_path_len(&path).map_err(|e| {
        format!(
            "relay socket path exceeds sun_path cap ({}): {e}",
            path.display()
        )
    })?;
    Ok(path)
}

/// Bind a private one-shot Unix socket under `runtime_dir`, notify Stage via `ConnectRemoteStream`,
/// accept Stage's peer-UID-verified connection, unlink the socket, and splice bytes until EOF.
pub fn relay_stream_to_stage<S: SpliceEndpoint>(
    guest_stream: S,
    runtime_dir: &Path,
    stage: Arc<dyn StageNotifier>,
    title: Option<String>,
    accept_timeout: Duration,
) -> Result<RelaySession, String> {
    relay_stream_to_stage_tracked(
        guest_stream,
        runtime_dir,
        stage,
        title,
        accept_timeout,
        None,
    )
}

fn relay_stream_to_stage_tracked<S: SpliceEndpoint>(
    guest_stream: S,
    runtime_dir: &Path,
    stage: Arc<dyn StageNotifier>,
    title: Option<String>,
    accept_timeout: Duration,
    active_counter: Option<Arc<AtomicU64>>,
) -> Result<RelaySession, String> {
    let uid = local_sock::current_euid();
    local_sock::ensure_socket_dir(runtime_dir, uid)
        .map_err(|e| format!("unsafe relay socket dir {}: {e}", runtime_dir.display()))?;

    let socket_path = allocate_short_relay_socket(runtime_dir)?;
    let _ = fs::remove_file(&socket_path);
    let mut path_guard = SocketPathGuard::new(socket_path.clone());

    let listener = UnixListener::bind(&socket_path)
        .map_err(|e| format!("failed binding relay socket {}: {e}", socket_path.display()))?;
    fs::set_permissions(&socket_path, fs::Permissions::from_mode(0o600)).map_err(|e| {
        format!(
            "failed chmod 0600 on relay socket {}: {e}",
            socket_path.display()
        )
    })?;
    listener
        .set_nonblocking(true)
        .map_err(|e| format!("failed setting relay listener nonblocking: {e}"))?;

    let addr = socket_path
        .to_str()
        .ok_or_else(|| "relay socket path is not valid UTF-8".to_owned())?;
    stage.connect_remote_stream(addr, title)?;

    let stage_stream = accept_one_verified(&listener, uid, accept_timeout)?;
    path_guard.unlink_now();
    drop(listener);

    let stage_read = stage_stream
        .try_clone()
        .map_err(|e| format!("failed cloning Stage relay stream: {e}"))?;
    let stage_closer = stage_stream
        .try_clone()
        .map_err(|e| format!("failed cloning Stage relay closer: {e}"))?;
    let guest_closer = guest_stream.clone();
    let close_endpoints: Arc<dyn Fn() + Send + Sync> = Arc::new(move || {
        guest_closer.force_close();
        let _ = stage_closer.shutdown(Shutdown::Both);
    });
    let mut stage_write = stage_stream;
    let mut guest_read = guest_stream.clone();
    let mut guest_write = guest_stream;

    let stats = Arc::new(Mutex::new(RelayStats::default()));
    let finished = Arc::new(AtomicBool::new(false));
    let done_count = Arc::new(AtomicU64::new(0));

    if let Some(ref counter) = active_counter {
        counter.fetch_add(1, Ordering::AcqRel);
    }

    let stats_g2s = Arc::clone(&stats);
    let fin_g2s = Arc::clone(&finished);
    let dc_g2s = Arc::clone(&done_count);
    let cnt_g2s = active_counter.clone();
    let join_guest_to_stage = thread::Builder::new()
        .name("appbox-relay-g2s".to_owned())
        .spawn(move || {
            let copied = copy_loop(&mut guest_read, &mut stage_write);
            let _ = stage_write.shutdown(Shutdown::Write);
            {
                let mut guard = stats_g2s
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                guard.guest_to_stage_bytes = copied;
            }
            if dc_g2s.fetch_add(1, Ordering::AcqRel) == 1 {
                mark_session_finished(&fin_g2s, cnt_g2s.as_deref());
            }
        })
        .map_err(|e| {
            mark_session_finished(&finished, active_counter.as_deref());
            format!("failed spawning guest->stage relay thread: {e}")
        })?;

    let stats_s2g = Arc::clone(&stats);
    let fin_s2g = Arc::clone(&finished);
    let dc_s2g = Arc::clone(&done_count);
    let cnt_s2g = active_counter.clone();
    let join_stage_to_guest = match thread::Builder::new()
        .name("appbox-relay-s2g".to_owned())
        .spawn(move || {
            let mut sr = stage_read;
            let copied = copy_loop(&mut sr, &mut guest_write);
            guest_write.half_close_write();
            {
                let mut guard = stats_s2g
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                guard.stage_to_guest_bytes = copied;
            }
            if dc_s2g.fetch_add(1, Ordering::AcqRel) == 1 {
                mark_session_finished(&fin_s2g, cnt_s2g.as_deref());
            }
        }) {
        Ok(h) => h,
        Err(e) => {
            (close_endpoints)();
            let _ = join_guest_to_stage.join();
            mark_session_finished(&finished, active_counter.as_deref());
            return Err(format!("failed spawning stage->guest relay thread: {e}"));
        }
    };

    Ok(RelaySession {
        socket_path,
        stats,
        finished,
        active_counter,
        close_endpoints,
        join_guest_to_stage: Some(join_guest_to_stage),
        join_stage_to_guest: Some(join_stage_to_guest),
    })
}

fn accept_one_verified(
    listener: &UnixListener,
    expected_uid: u32,
    timeout: Duration,
) -> Result<UnixStream, String> {
    let deadline = Instant::now() + timeout;
    loop {
        match listener.accept() {
            Ok((stream, _)) => {
                stream
                    .set_nonblocking(false)
                    .map_err(|e| format!("failed clearing nonblocking on Stage stream: {e}"))?;
                local_sock::verify_peer_uid(&stream, expected_uid).map_err(|e| {
                    let _ = stream.shutdown(Shutdown::Both);
                    format!("refusing Stage relay peer with wrong UID: {e}")
                })?;
                return Ok(stream);
            }
            Err(e) if e.kind() == io::ErrorKind::WouldBlock => {
                let now = Instant::now();
                let Some(rem) = deadline.checked_duration_since(now) else {
                    return Err(format!(
                        "timed out after {}ms waiting for Stage to accept relay socket",
                        timeout.as_millis()
                    ));
                };
                let timeout_ms = i32::try_from(rem.as_millis().max(1)).unwrap_or(i32::MAX);
                let mut pfd = libc::pollfd {
                    fd: listener.as_raw_fd(),
                    events: libc::POLLIN,
                    revents: 0,
                };
                // SAFETY: `pfd` points to one valid `pollfd` struct for an open listener FD.
                let rc = unsafe { libc::poll(&raw mut pfd, 1, timeout_ms) };
                if rc < 0 {
                    let err = io::Error::last_os_error();
                    if err.kind() == io::ErrorKind::Interrupted {
                        continue;
                    }
                    return Err(format!("poll() on relay listener failed: {err}"));
                }
                if rc == 0 {
                    return Err(format!(
                        "timed out after {}ms waiting for Stage to accept relay socket",
                        timeout.as_millis()
                    ));
                }
            }
            Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
            Err(e) => return Err(format!("accept() on relay listener failed: {e}")),
        }
    }
}

fn copy_loop<R: Read, W: Write>(reader: &mut R, writer: &mut W) -> u64 {
    let mut buf = vec![0u8; SPLICE_BUF_BYTES];
    let mut total: u64 = 0;
    loop {
        match reader.read(&mut buf) {
            Ok(0) => break,
            Ok(n) => {
                if writer.write_all(&buf[..n]).is_err() {
                    break;
                }
                total += n as u64;
            }
            Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
            Err(_) => break,
        }
    }
    total
}

/// Active host-side listener accepting guest per-toplevel `vsock` connections on port `5001`
/// and relaying each into Stage.
pub struct VsockRemoteRelay {
    shutdown: Arc<AtomicBool>,
    active_count: Arc<AtomicU64>,
    accept_thread: Option<JoinHandle<()>>,
}

impl VsockRemoteRelay {
    /// Start listening on [`REMOTE_STREAM_VSOCK_PORT`] (`5001`) on `vm` and relaying each
    /// accepted guest stream into Stage via `stage`.
    pub fn start(
        vm: &VzVm,
        runtime_dir: PathBuf,
        stage: Arc<dyn StageNotifier>,
        default_title: Option<String>,
    ) -> Result<Self, String> {
        let rx = vm
            .vsock_listen(REMOTE_STREAM_VSOCK_PORT)
            .map_err(|e| format!("failed listening on vsock :{REMOTE_STREAM_VSOCK_PORT}: {e}"))?;
        let shutdown = Arc::new(AtomicBool::new(false));
        let active_count = Arc::new(AtomicU64::new(0));
        let sh_bg = Arc::clone(&shutdown);
        let active_bg = Arc::clone(&active_count);

        let accept_thread = thread::Builder::new()
            .name("appbox-vsock-relay".to_owned())
            .spawn(move || {
                let mut sessions: Vec<RelaySession> = Vec::new();
                while let Ok(stream) = rx.recv() {
                    if sh_bg.load(Ordering::Acquire) {
                        break;
                    }
                    sessions.retain(|s| !s.is_finished());
                    if sessions.len() >= MAX_RELAY_SESSIONS {
                        eprintln!(
                            "glyph-appbox: refusing excess guest stream (cap {MAX_RELAY_SESSIONS})"
                        );
                        stream.force_close();
                        continue;
                    }
                    match relay_stream_to_stage_tracked(
                        stream,
                        &runtime_dir,
                        Arc::clone(&stage),
                        default_title.clone(),
                        DEFAULT_ACCEPT_TIMEOUT,
                        Some(Arc::clone(&active_bg)),
                    ) {
                        Ok(session) => {
                            sessions.push(session);
                        }
                        Err(err) => {
                            eprintln!("glyph-appbox: remote relay handoff failed: {err}");
                        }
                    }
                }
                for session in &sessions {
                    session.force_close();
                }
                for session in sessions {
                    let _ = session.join();
                }
                active_bg.store(0, Ordering::Release);
            })
            .map_err(|e| format!("failed spawning vsock relay thread: {e}"))?;

        Ok(Self {
            shutdown,
            active_count,
            accept_thread: Some(accept_thread),
        })
    }

    /// Number of currently active relayed surface streams.
    #[must_use]
    pub fn active_sessions(&self) -> u64 {
        self.active_count.load(Ordering::Acquire)
    }

    /// Signal the relay loop to stop (caller should also call `vm.vsock_unlisten(5001)` so the
    /// channel closes cleanly).
    pub fn stop(&mut self) {
        self.shutdown.store(true, Ordering::Release);
        if let Some(handle) = self.accept_thread.take() {
            let _ = handle.join();
        }
    }
}

impl Drop for VsockRemoteRelay {
    fn drop(&mut self) {
        self.shutdown.store(true, Ordering::Release);
    }
}

#[cfg(test)]
mod tests {
    use std::sync::mpsc;

    use glyph_port::remote::{
        read_packet, write_packet, FrameEncoding, RemotePacket, TileBatch, TileRect,
    };
    use glyph_port::{ColorSpace, ContentKind, PixelFormat, SurfaceMeta, REMOTE_PROTOCOL_VERSION};

    use super::*;

    #[derive(Clone)]
    struct TestUnixEndpoint(Arc<UnixStream>);

    impl Read for TestUnixEndpoint {
        fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
            (&*self.0).read(buf)
        }
    }

    impl Write for TestUnixEndpoint {
        fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
            (&*self.0).write(buf)
        }

        fn flush(&mut self) -> io::Result<()> {
            (&*self.0).flush()
        }
    }

    impl SpliceEndpoint for TestUnixEndpoint {
        fn half_close_write(&self) {
            let _ = self.0.shutdown(Shutdown::Write);
        }
    }

    struct ChannelStageNotifier {
        tx: mpsc::Sender<(String, Option<String>)>,
    }

    impl StageNotifier for ChannelStageNotifier {
        fn connect_remote_stream(&self, addr: &str, title: Option<String>) -> Result<(), String> {
            self.tx
                .send((addr.to_owned(), title))
                .map_err(|e| format!("send addr failed: {e}"))
        }
    }

    #[test]
    fn relay_splices_real_remote_v2_packets_over_short_unix_socket_and_cleans_up() {
        let uid = local_sock::current_euid();
        let runtime_dir = PathBuf::from(format!("/tmp/abx-t-{uid}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&runtime_dir);
        local_sock::ensure_socket_dir(&runtime_dir, uid).expect("runtime dir");

        let (guest_peer, relay_guest_side) = UnixStream::pair().expect("guest unix pair");
        let (addr_tx, addr_rx) = mpsc::channel();
        let notifier = Arc::new(ChannelStageNotifier { tx: addr_tx });

        // Stage side connects once ConnectRemoteStream announces the short Unix socket.
        let stage_thread = thread::spawn(move || {
            let (addr, title) = addr_rx.recv().expect("receive ConnectRemoteStream addr");
            assert!(
                addr.len() < 104,
                "announced socket path {addr} ({} bytes) exceeds 104-byte sun_path cap",
                addr.len()
            );
            assert_eq!(title.as_deref(), Some("linux-demo"));
            let mut sock = UnixStream::connect(&addr).expect("Stage connect relay socket");

            let hello = read_packet(&mut sock).expect("read Hello");
            assert!(matches!(
                hello,
                RemotePacket::Hello {
                    version: REMOTE_PROTOCOL_VERSION,
                    ..
                }
            ));

            let batch = read_packet(&mut sock).expect("read TileBatch");
            assert!(matches!(batch, RemotePacket::TileBatch(_)));

            write_packet(
                &mut sock,
                &RemotePacket::Configure {
                    serial: 9,
                    width: 800,
                    height: 600,
                    scale_fp8: 512,
                },
            )
            .expect("send Configure");
            write_packet(&mut sock, &RemotePacket::Close).expect("send Close");
            let _ = sock.shutdown(Shutdown::Write);
        });

        let session = relay_stream_to_stage(
            TestUnixEndpoint(Arc::new(relay_guest_side)),
            &runtime_dir,
            notifier,
            Some("linux-demo".to_owned()),
            Duration::from_secs(5),
        )
        .expect("relay_stream_to_stage");

        // One-shot relay socket must be unlinked immediately after Stage accepted.
        assert!(!session.socket_path().exists());

        // Guest sends Hello + TileBatch and receives Configure + Close back through the relay.
        let mut guest = guest_peer;
        write_packet(
            &mut guest,
            &RemotePacket::Hello {
                version: REMOTE_PROTOCOL_VERSION,
                meta: SurfaceMeta {
                    title: "foot".to_owned(),
                    app_id: "foot".to_owned(),
                    kind: ContentKind::ExternalTexture,
                    ..SurfaceMeta::default()
                },
                inflight_window: 1,
                max_dim: 4096,
            },
        )
        .expect("guest write Hello");
        write_packet(
            &mut guest,
            &RemotePacket::TileBatch(TileBatch {
                layer: 0,
                batch_seq: 1,
                surface_gen: 1,
                ack_configure: 0,
                surface_w: 64,
                surface_h: 64,
                scale_fp8: 256,
                format: PixelFormat::Bgra8,
                color_space: ColorSpace::Srgb,
                full_frame: true,
                premultiplied: false,
                rects: vec![TileRect {
                    x: 0,
                    y: 0,
                    w: 64,
                    h: 64,
                    codec: FrameEncoding::Raw,
                    solid_fill: true,
                    payload: vec![0x11, 0x22, 0x33, 0xFF],
                }],
            }),
        )
        .expect("guest write TileBatch");
        let _ = guest.shutdown(Shutdown::Write);

        let cfg_pkt = read_packet(&mut guest).expect("guest read Configure");
        assert_eq!(
            cfg_pkt,
            RemotePacket::Configure {
                serial: 9,
                width: 800,
                height: 600,
                scale_fp8: 512,
            }
        );
        let close_pkt = read_packet(&mut guest).expect("guest read Close");
        assert_eq!(close_pkt, RemotePacket::Close);

        stage_thread.join().expect("stage thread");
        let stats = session.join();
        assert!(stats.guest_to_stage_bytes > 0);
        assert!(stats.stage_to_guest_bytes > 0);
        let _ = fs::remove_dir_all(&runtime_dir);
    }

    #[test]
    fn tracked_relay_session_decrements_active_counter_immediately_on_eof() {
        let uid = local_sock::current_euid();
        let runtime_dir = PathBuf::from(format!("/tmp/abx-cnt-{uid}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&runtime_dir);
        local_sock::ensure_socket_dir(&runtime_dir, uid).expect("runtime dir");

        let (guest_peer, relay_guest_side) = UnixStream::pair().expect("guest unix pair");
        let (addr_tx, addr_rx) = mpsc::channel();
        let notifier = Arc::new(ChannelStageNotifier { tx: addr_tx });
        let active = Arc::new(AtomicU64::new(0));

        let stage_thread = thread::spawn(move || {
            let (addr, _) = addr_rx.recv().unwrap();
            let sock = UnixStream::connect(&addr).unwrap();
            let _ = sock.shutdown(Shutdown::Both);
        });

        let session = relay_stream_to_stage_tracked(
            TestUnixEndpoint(Arc::new(relay_guest_side)),
            &runtime_dir,
            notifier,
            None,
            Duration::from_secs(5),
            Some(Arc::clone(&active)),
        )
        .expect("relay_stream_to_stage_tracked");

        let _ = guest_peer.shutdown(Shutdown::Both);
        stage_thread.join().unwrap();

        let deadline = Instant::now() + Duration::from_secs(3);
        while active.load(Ordering::Acquire) != 0 && Instant::now() < deadline {
            thread::sleep(Duration::from_millis(10));
        }
        assert_eq!(active.load(Ordering::Acquire), 0);
        assert!(session.is_finished());
        let _ = session.join();
        assert_eq!(active.load(Ordering::Acquire), 0);
        let _ = fs::remove_dir_all(&runtime_dir);
    }
}
