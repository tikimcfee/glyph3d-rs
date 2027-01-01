//! Where each toplevel's remote v2 stream comes from, and Stage's ControlPort announcement.
//!
//! - [`StreamSource::Listen`]: the daemon listens on one Unix socket; Stage dials it once per
//!   pane (`ConnectRemoteStream`), and each accepted connection takes the oldest toplevel still
//!   waiting for a stream.
//! - [`StreamSource::Connect`]: the daemon dials a Unix socket per toplevel (a relay).
//! - [`StreamSource::Vsock`]: the daemon dials the VM host per toplevel over `AF_VSOCK`
//!   (`glyph-appboxd` relays each connection onto Stage).
use std::io::{BufRead, BufReader, Write};
use std::os::unix::fs::FileTypeExt;
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::time::Duration;

use glyph_port::{ControlCommand, ControlRequest, ControlResponse};

/// How long a write to Stage may block before the stream counts as dead.
pub const STREAM_WRITE_TIMEOUT: Duration = Duration::from_secs(5);

/// How long the ControlPort has to answer an announcement.
const CONTROL_TIMEOUT: Duration = Duration::from_secs(5);

/// Vsock address of the VM host (`VMADDR_CID_HOST`).
pub const VSOCK_CID_HOST: u32 = glyph_appbox_ctl::VMADDR_CID_HOST;

/// Per-toplevel stream port on the VM host.
pub const VSOCK_STREAM_PORT: u32 = glyph_appbox_ctl::REMOTE_STREAM_VSOCK_PORT;

/// Where per-toplevel streams come from.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum StreamSource {
    Listen(PathBuf),
    Connect(PathBuf),
    Vsock { cid: u32, port: u32 },
}

/// Bind `path` (mode `0o600`), replacing a stale socket file but nothing else.
///
/// # Errors
/// When `path` exists and is not a socket, or binding fails.
pub fn bind_listener(path: &Path) -> Result<UnixListener, String> {
    if let Ok(meta) = std::fs::symlink_metadata(path) {
        if !meta.file_type().is_socket() {
            return Err(format!("{} exists and is not a socket", path.display()));
        }
        std::fs::remove_file(path).map_err(|e| format!("remove stale {}: {e}", path.display()))?;
    }
    let l = UnixListener::bind(path).map_err(|e| format!("bind {}: {e}", path.display()))?;
    use std::os::unix::fs::PermissionsExt;
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600))
        .map_err(|e| format!("chmod 0600 {}: {e}", path.display()))?;
    Ok(l)
}

/// Dial a per-toplevel stream (the `Connect` and `Vsock` sources).
///
/// # Errors
/// When the connection fails, or for `Listen` (which accepts instead).
pub fn dial(source: &StreamSource) -> Result<UnixStream, String> {
    match source {
        StreamSource::Listen(_) => Err("a listening source accepts, it does not dial".to_owned()),
        StreamSource::Connect(p) => {
            UnixStream::connect(p).map_err(|e| format!("connect {}: {e}", p.display()))
        }
        StreamSource::Vsock { cid, port } => vsock_connect(*cid, *port),
    }
}

#[cfg(target_os = "linux")]
fn vsock_connect(cid: u32, port: u32) -> Result<UnixStream, String> {
    use std::os::fd::{FromRawFd, OwnedFd};
    // SAFETY: plain socket(2) call; the result is checked before use.
    let fd = unsafe { libc::socket(libc::AF_VSOCK, libc::SOCK_STREAM | libc::SOCK_CLOEXEC, 0) };
    if fd < 0 {
        return Err(format!("vsock socket: {}", std::io::Error::last_os_error()));
    }
    // SAFETY: socket(2) returned a fresh fd that nothing else owns.
    let fd = unsafe { OwnedFd::from_raw_fd(fd) };
    // SAFETY: sockaddr_vm is plain old data; all-zero is a valid starting value.
    let mut addr: libc::sockaddr_vm = unsafe { std::mem::zeroed() };
    addr.svm_family = libc::AF_VSOCK as libc::sa_family_t;
    addr.svm_cid = cid;
    addr.svm_port = port;
    let len = std::mem::size_of::<libc::sockaddr_vm>() as libc::socklen_t;
    use std::os::fd::AsRawFd;
    // SAFETY: `addr` is a live, initialized sockaddr_vm of `len` bytes.
    let rc = unsafe { libc::connect(fd.as_raw_fd(), std::ptr::from_ref(&addr).cast(), len) };
    if rc != 0 {
        return Err(format!(
            "vsock connect {cid}:{port}: {}",
            std::io::Error::last_os_error()
        ));
    }
    // A connected SOCK_STREAM: std's UnixStream reads, writes and shuts it down like any
    // stream socket (only its address accessors assume AF_UNIX, and nothing calls them).
    Ok(UnixStream::from(fd))
}

#[cfg(not(target_os = "linux"))]
fn vsock_connect(_cid: u32, _port: u32) -> Result<UnixStream, String> {
    Err("AF_VSOCK streams are Linux-only".to_owned())
}

/// Ask Stage's ControlPort at `control` to dial `addr` as a remote stream pane titled `title`.
///
/// # Errors
/// When the ControlPort cannot be reached or refuses.
pub fn announce(control: &Path, addr: &str, title: &str) -> Result<(), String> {
    let mut s =
        UnixStream::connect(control).map_err(|e| format!("connect {}: {e}", control.display()))?;
    let _ = s.set_read_timeout(Some(CONTROL_TIMEOUT));
    let _ = s.set_write_timeout(Some(CONTROL_TIMEOUT));
    let req = ControlRequest {
        id: 1,
        command: ControlCommand::ConnectRemoteStream {
            addr: addr.to_owned(),
            title: Some(title.to_owned()),
        },
    };
    let mut line = serde_json::to_vec(&req).map_err(|e| format!("encode control request: {e}"))?;
    line.push(b'\n');
    s.write_all(&line)
        .map_err(|e| format!("write control request: {e}"))?;
    let mut reply = String::new();
    BufReader::new(&s)
        .read_line(&mut reply)
        .map_err(|e| format!("read control reply: {e}"))?;
    let r: ControlResponse =
        serde_json::from_str(reply.trim()).map_err(|e| format!("control reply {reply:?}: {e}"))?;
    if r.ok {
        Ok(())
    } else {
        Err(format!(
            "ControlPort refused ConnectRemoteStream: {}",
            r.error.unwrap_or_default()
        ))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn dir(tag: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("ggl-{}-{tag}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        d
    }

    #[test]
    fn bind_replaces_a_stale_socket_but_not_a_file() {
        let d = dir("bind");
        let sock = d.join("s.sock");
        drop(bind_listener(&sock).expect("first bind"));
        let _l = bind_listener(&sock).expect("stale socket replaced");
        let file = d.join("f");
        std::fs::write(&file, b"x").unwrap();
        assert!(bind_listener(&file).is_err());
        assert_eq!(std::fs::read(&file).unwrap(), b"x");
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn announce_sends_one_connect_remote_stream_line() {
        let d = dir("announce");
        let control = d.join("control.sock");
        let l = bind_listener(&control).unwrap();
        let t = std::thread::spawn(move || {
            let (s, _) = l.accept().unwrap();
            let mut line = String::new();
            BufReader::new(&s).read_line(&mut line).unwrap();
            (&s).write_all(b"{\"id\":1,\"ok\":true}\n").unwrap();
            serde_json::from_str::<ControlRequest>(line.trim()).unwrap()
        });
        announce(&control, "unix:/x/s.sock", "foot").expect("announce");
        let req = t.join().unwrap();
        assert_eq!(
            req.command,
            ControlCommand::ConnectRemoteStream {
                addr: "unix:/x/s.sock".into(),
                title: Some("foot".into())
            }
        );
        let _ = std::fs::remove_dir_all(&d);
    }
}
