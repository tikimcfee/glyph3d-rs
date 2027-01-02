//! Subprocess integration tests proving `g3d-desk worker` handles real `SIGTERM` cleanly:
//! sends `PairedControlMsg::Close { reason: Some("host g3d-desk restarting") }` on `ctrl_fd`
//! and exits with status `0` (zero wall-clock sleeps, RAII child cleanup on panic).

#![cfg(unix)]

use std::os::fd::{AsFd as _, AsRawFd as _};
use std::os::unix::net::UnixStream;
use std::os::unix::process::CommandExt as _;
use std::process::{Child, Command, ExitStatus, Stdio};
use std::time::{Duration, Instant};

use glyph_media::{read_ctrl_msg, PairedControlMsg};
use local_sock::send_with_fds;

const EXPECTED_SHUTDOWN_REASON: &str = "host g3d-desk restarting";

/// RAII child guard ensuring a spawned `g3d-desk worker` is always killed and reaped even if an
/// assertion panics.
struct WorkerGuard {
    child: Option<Child>,
}

impl WorkerGuard {
    fn new(child: Child) -> Self {
        Self { child: Some(child) }
    }

    fn pid(&self) -> libc::pid_t {
        libc::pid_t::try_from(self.child.as_ref().expect("child present").id())
            .expect("child pid fits pid_t")
    }

    fn send_signal(&self, sig: libc::c_int) {
        let pid = self.pid();
        assert!(pid > 0, "invalid child pid {pid}");
        // SAFETY: sending a termination signal exclusively to our own spawned worker child PID.
        let rc = unsafe { libc::kill(pid, sig) };
        assert_eq!(
            rc,
            0,
            "kill({pid}, {sig}) failed: {}",
            std::io::Error::last_os_error()
        );
    }

    /// Send `sig` to our worker child, tolerating `ESRCH` when the child has already exited.
    fn send_signal_allow_exited(&self, sig: libc::c_int) {
        let pid = self.pid();
        assert!(pid > 0, "invalid child pid {pid}");
        // SAFETY: sending a termination signal exclusively to our own spawned worker child PID.
        let rc = unsafe { libc::kill(pid, sig) };
        if rc != 0 {
            let err = std::io::Error::last_os_error();
            assert_eq!(
                err.raw_os_error(),
                Some(libc::ESRCH),
                "kill({pid}, {sig}) failed unexpectedly: {err}"
            );
        }
    }

    fn send_sigterm(&self) {
        self.send_signal(libc::SIGTERM);
    }

    fn wait_exit(mut self) -> ExitStatus {
        self.child
            .take()
            .expect("child present")
            .wait()
            .expect("wait worker child")
    }
}

impl Drop for WorkerGuard {
    fn drop(&mut self) {
        if let Some(mut c) = self.child.take() {
            let _ = c.kill();
            let _ = c.wait();
        }
    }
}

/// Spawn `g3d-desk worker` with an anonymous `UnixStream::pair()` FD handoff matching
/// `supervisor::spawn_ephemeral_worker`, returning `(guard, peer_ctrl, peer_data)`.
fn spawn_worker(extra_args: &[&str]) -> (WorkerGuard, UnixStream, UnixStream) {
    let (parent_ipc, child_ipc) = UnixStream::pair().expect("worker ipc socketpair");
    let (worker_ctrl, peer_ctrl) = UnixStream::pair().expect("ctrl socketpair");
    let (worker_data, peer_data) = UnixStream::pair().expect("data socketpair");

    peer_ctrl
        .set_read_timeout(Some(Duration::from_secs(5)))
        .expect("ctrl read timeout");
    peer_data
        .set_read_timeout(Some(Duration::from_secs(5)))
        .expect("data read timeout");

    let child_raw_fd = child_ipc.as_raw_fd();
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_g3d-desk"));
    cmd.arg("worker")
        .arg("--ipc-fd")
        .arg(child_raw_fd.to_string())
        .arg("--data-sock")
        .arg("/tmp/unused-data.sock")
        .arg("--caller")
        .arg("sigterm-test")
        .args(extra_args)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::inherit());

    // SAFETY: clears `FD_CLOEXEC` exclusively on `child_raw_fd` inside the forked child prior to
    // `exec` using async-signal-safe `fcntl(2)`.
    unsafe {
        cmd.pre_exec(move || {
            let flags = libc::fcntl(child_raw_fd, libc::F_GETFD);
            if flags < 0 {
                return Err(std::io::Error::last_os_error());
            }
            if libc::fcntl(child_raw_fd, libc::F_SETFD, flags & !libc::FD_CLOEXEC) < 0 {
                return Err(std::io::Error::last_os_error());
            }
            Ok(())
        });
    }

    let guard = WorkerGuard::new(cmd.spawn().expect("spawn g3d-desk worker"));
    drop(child_ipc);

    let fds = [worker_ctrl.as_fd(), worker_data.as_fd()];
    send_with_fds(&parent_ipc, b"G3DW", &fds).expect("send worker FDs");
    drop(worker_ctrl);
    drop(worker_data);
    drop(parent_ipc);

    (guard, peer_ctrl, peer_data)
}

#[test]
fn screen_test_pattern_worker_sends_close_reason_and_exits_zero_on_sigterm() {
    let (guard, mut peer_ctrl, _peer_data) =
        spawn_worker(&["--mode", "screen", "--test-pattern", "--codec", "raw"]);

    // Wait deterministically until the worker has completed IPC handoff, installed its signal
    // guard, and entered the live desk session (marked by `Hello`).
    let hello = read_ctrl_msg(&mut peer_ctrl).expect("read initial Hello from screen worker");
    assert!(
        matches!(hello, PairedControlMsg::Hello { .. }),
        "expected Hello, got {hello:?}"
    );

    let t0 = Instant::now();
    guard.send_sigterm();

    let close_msg = read_ctrl_msg(&mut peer_ctrl).expect("read Close after SIGTERM");
    assert_eq!(
        close_msg,
        PairedControlMsg::Close {
            reason: Some(EXPECTED_SHUTDOWN_REASON.to_owned()),
        }
    );

    let status = guard.wait_exit();
    assert!(
        status.success(),
        "screen worker must exit 0 on graceful SIGTERM, got {status}"
    );
    assert!(
        t0.elapsed() < Duration::from_secs(3),
        "screen worker took too long to exit after SIGTERM: {:?}",
        t0.elapsed()
    );
}

#[test]
fn rt_audio_test_tone_worker_sends_close_reason_and_exits_zero_on_sigterm() {
    let (guard, mut peer_ctrl, _peer_data) = spawn_worker(&["--mode", "rt", "--audio-test-tone"]);

    // Wait deterministically until the RT audio worker has completed IPC handoff, installed its
    // signal guard, and announced `AudioConfig`.
    let cfg = read_ctrl_msg(&mut peer_ctrl).expect("read initial AudioConfig from rt worker");
    assert!(
        matches!(cfg, PairedControlMsg::AudioConfig { enabled: true, .. }),
        "expected AudioConfig, got {cfg:?}"
    );

    let t0 = Instant::now();
    guard.send_sigterm();

    let close_msg = read_ctrl_msg(&mut peer_ctrl).expect("read Close after SIGTERM");
    assert_eq!(
        close_msg,
        PairedControlMsg::Close {
            reason: Some(EXPECTED_SHUTDOWN_REASON.to_owned()),
        }
    );

    let status = guard.wait_exit();
    assert!(
        status.success(),
        "rt audio worker must exit 0 on graceful SIGTERM, got {status}"
    );
    assert!(
        t0.elapsed() < Duration::from_secs(3),
        "rt audio worker took too long to exit after SIGTERM: {:?}",
        t0.elapsed()
    );
}

#[test]
fn screen_worker_survives_back_to_back_sigint_and_sigterm_with_close_reason_and_exit_zero() {
    let (guard, mut peer_ctrl, _peer_data) =
        spawn_worker(&["--mode", "screen", "--test-pattern", "--codec", "raw"]);

    let hello = read_ctrl_msg(&mut peer_ctrl).expect("read initial Hello from screen worker");
    assert!(
        matches!(hello, PairedControlMsg::Hello { .. }),
        "expected Hello, got {hello:?}"
    );

    // Model interactive Ctrl-C (`SIGINT` to the process group) followed by `g3d-desk serve`
    // forwarding `SIGTERM` once the worker has already entered teardown (signaled deterministically
    // by `Close`): the worker's `SignalGuard` must stay armed through teardown so the follow-up
    // `SIGTERM` cannot kill it by signal before exiting `0`.
    let t0 = Instant::now();
    guard.send_signal(libc::SIGINT);

    let close_msg = read_ctrl_msg(&mut peer_ctrl).expect("read Close after SIGINT");
    assert_eq!(
        close_msg,
        PairedControlMsg::Close {
            reason: Some(EXPECTED_SHUTDOWN_REASON.to_owned()),
        }
    );

    guard.send_signal_allow_exited(libc::SIGTERM);

    let status = guard.wait_exit();
    assert!(
        status.success(),
        "worker must ignore repeated SIGTERM during teardown and exit 0, got {status}"
    );
    assert!(
        t0.elapsed() < Duration::from_secs(3),
        "worker took too long to exit after SIGINT+SIGTERM: {:?}",
        t0.elapsed()
    );
}
