//! Cross-platform Unix `SCM_RIGHTS` file-descriptor passing over `UnixStream`.
//!
//! Pure `libc`, works on both Linux (glibc and musl) and macOS:
//! - Uses `std::mem::zeroed::<libc::msghdr>()` so platform-private padding fields are always
//!   valid across glibc, musl, and Darwin.
//! - Uses `MSG_CMSG_CLOEXEC` on Linux and immediately applies `fcntl(fd, F_SETFD, FD_CLOEXEC)`
//!   on non-Linux Unix (macOS) so received FDs never leak across `exec`.
//! - Wraps every received FD in [`OwnedFd`] before checking `MSG_CTRUNC` so error paths never
//!   leak file descriptors.

use std::io;
use std::os::fd::{AsFd, AsRawFd, BorrowedFd, FromRawFd, OwnedFd, RawFd};
use std::os::unix::net::UnixStream;

/// Maximum file descriptors transferred in a single `sendmsg`/`recvmsg` call.
pub const MAX_PASS_FDS: usize = 16;

#[cfg(target_os = "linux")]
const SEND_FLAGS: libc::c_int = libc::MSG_NOSIGNAL;
#[cfg(not(target_os = "linux"))]
const SEND_FLAGS: libc::c_int = 0;

#[cfg(target_os = "linux")]
const RECV_FLAGS: libc::c_int = libc::MSG_CMSG_CLOEXEC;
#[cfg(not(target_os = "linux"))]
const RECV_FLAGS: libc::c_int = 0;

/// Send `payload` together with `fds` over `stream` in a single `sendmsg(2)` call using
/// `SCM_RIGHTS`.
///
/// Unix domain `SOCK_STREAM` sockets require at least one payload byte whenever ancillary data
/// (`fds`) is attached; passing an empty `payload` with non-empty `fds` returns
/// [`io::ErrorKind::InvalidInput`].
///
/// # Errors
/// Returns an I/O error if `payload` is empty while `fds` is non-empty, `fds.len() > MAX_PASS_FDS`,
/// or `sendmsg(2)` fails.
pub fn send_with_fds(
    stream: &UnixStream,
    payload: &[u8],
    fds: &[BorrowedFd<'_>],
) -> io::Result<usize> {
    if fds.len() > MAX_PASS_FDS {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!(
                "cannot pass {} fds in one SCM_RIGHTS message (max {MAX_PASS_FDS})",
                fds.len()
            ),
        ));
    }
    if payload.is_empty() && !fds.is_empty() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "SCM_RIGHTS requires at least 1 payload byte",
        ));
    }
    if payload.is_empty() {
        return Ok(0);
    }

    let mut raw_fds = [0 as RawFd; MAX_PASS_FDS];
    for (slot, fd) in raw_fds.iter_mut().zip(fds.iter()) {
        *slot = fd.as_raw_fd();
    }

    let mut iov = libc::iovec {
        iov_base: payload.as_ptr().cast_mut().cast(),
        iov_len: payload.len(),
    };

    let fds_bytes = (fds.len() * std::mem::size_of::<RawFd>()) as u32;
    let cmsg_space = if fds.is_empty() {
        0usize
    } else {
        // SAFETY: `CMSG_SPACE` is a pure size calculation on `u32` byte lengths.
        unsafe { libc::CMSG_SPACE(fds_bytes) as usize }
    };
    let word_count = cmsg_space.div_ceil(std::mem::size_of::<usize>());
    let mut cmsg_buf = vec![0usize; word_count];

    // SAFETY: zero-initializing `msghdr` handles platform-private padding fields on musl/macOS.
    let mut msg: libc::msghdr = unsafe { std::mem::zeroed() };
    msg.msg_iov = &mut iov;
    msg.msg_iovlen = 1 as _;

    if !fds.is_empty() {
        msg.msg_control = cmsg_buf.as_mut_ptr().cast();
        msg.msg_controllen = cmsg_space as _;
        // SAFETY: `msg.msg_control` is `usize`-aligned and `msg_controllen == CMSG_SPACE(fds_bytes)`
        // is large enough for one `cmsghdr` + `fds_bytes` payload.
        unsafe {
            let cmsg = libc::CMSG_FIRSTHDR(&msg);
            if cmsg.is_null() {
                return Err(io::Error::other("CMSG_FIRSTHDR returned null"));
            }
            (*cmsg).cmsg_level = libc::SOL_SOCKET;
            (*cmsg).cmsg_type = libc::SCM_RIGHTS;
            (*cmsg).cmsg_len = libc::CMSG_LEN(fds_bytes) as _;
            std::ptr::copy_nonoverlapping(
                raw_fds.as_ptr().cast::<u8>(),
                libc::CMSG_DATA(cmsg),
                fds_bytes as usize,
            );
        }
    }

    loop {
        // SAFETY: `stream` is an open socket FD and `msg`, `iov`, `payload`, and `cmsg_buf` all
        // remain live for the duration of `sendmsg`.
        let rc = unsafe { libc::sendmsg(stream.as_raw_fd(), &msg, SEND_FLAGS) };
        if rc < 0 {
            let err = io::Error::last_os_error();
            if err.kind() == io::ErrorKind::Interrupted {
                continue;
            }
            return Err(err);
        }
        return Ok(rc as usize);
    }
}

/// Receive payload bytes and up to `max_fds` file descriptors from `stream` via `recvmsg(2)` and
/// `SCM_RIGHTS`.
///
/// Every received FD has `FD_CLOEXEC` set (via `MSG_CMSG_CLOEXEC` on Linux or `fcntl` on macOS)
/// and is returned as an [`OwnedFd`]. If the kernel sets `MSG_CTRUNC` (control buffer truncated),
/// all received FDs are closed cleanly and [`io::ErrorKind::InvalidData`] is returned.
///
/// # Errors
/// Returns an I/O error if `buf` is empty, `max_fds > MAX_PASS_FDS`, control data is truncated,
/// or `recvmsg(2)` fails.
pub fn recv_with_fds(
    stream: &UnixStream,
    buf: &mut [u8],
    max_fds: usize,
) -> io::Result<(usize, Vec<OwnedFd>)> {
    if buf.is_empty() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "recv_with_fds requires a non-empty payload buffer",
        ));
    }
    if max_fds > MAX_PASS_FDS {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("max_fds {max_fds} exceeds MAX_PASS_FDS ({MAX_PASS_FDS})"),
        ));
    }

    let mut iov = libc::iovec {
        iov_base: buf.as_mut_ptr().cast(),
        iov_len: buf.len(),
    };

    let fds_bytes = (max_fds * std::mem::size_of::<RawFd>()) as u32;
    let cmsg_space = if max_fds == 0 {
        0usize
    } else {
        // SAFETY: pure size calculation.
        unsafe { libc::CMSG_SPACE(fds_bytes) as usize }
    };
    let word_count = cmsg_space.div_ceil(std::mem::size_of::<usize>());
    let mut cmsg_buf = vec![0usize; word_count];

    // SAFETY: zero-initializing `msghdr` handles platform-private padding fields on musl/macOS.
    let mut msg: libc::msghdr = unsafe { std::mem::zeroed() };
    msg.msg_iov = &mut iov;
    msg.msg_iovlen = 1 as _;
    if cmsg_space > 0 {
        msg.msg_control = cmsg_buf.as_mut_ptr().cast();
        msg.msg_controllen = cmsg_space as _;
    }

    let n = loop {
        // SAFETY: `stream` is an open socket FD and `msg`, `iov`, `buf`, and `cmsg_buf` all
        // remain live for the duration of `recvmsg`.
        let rc = unsafe { libc::recvmsg(stream.as_raw_fd(), &mut msg, RECV_FLAGS) };
        if rc < 0 {
            let err = io::Error::last_os_error();
            if err.kind() == io::ErrorKind::Interrupted {
                continue;
            }
            return Err(err);
        }
        break rc as usize;
    };

    // Own every received FD first so error returns (such as `MSG_CTRUNC`) never leak FDs.
    let mut owned_fds = Vec::new();
    if cmsg_space > 0 && (msg.msg_controllen as usize) > 0 {
        // SAFETY: `CMSG_LEN(0)` is a pure constant calculation.
        let hdr_len = unsafe { libc::CMSG_LEN(0) as usize };
        // SAFETY: `msg` was populated by `recvmsg` using our aligned `cmsg_buf`.
        let mut cmsg = unsafe { libc::CMSG_FIRSTHDR(&msg) };
        while !cmsg.is_null() {
            // SAFETY: `cmsg` is a valid header returned by `CMSG_FIRSTHDR`/`CMSG_NXTHDR`.
            let (level, kind, len) = unsafe {
                (
                    (*cmsg).cmsg_level,
                    (*cmsg).cmsg_type,
                    (*cmsg).cmsg_len as usize,
                )
            };
            if level == libc::SOL_SOCKET && kind == libc::SCM_RIGHTS && len >= hdr_len {
                let data_bytes = len - hdr_len;
                let fd_count = data_bytes / std::mem::size_of::<RawFd>();
                // SAFETY: `CMSG_DATA(cmsg)` points to `data_bytes` of valid FD payload inside `cmsg_buf`.
                let data_ptr = unsafe { libc::CMSG_DATA(cmsg) };
                for idx in 0..fd_count {
                    // SAFETY: `idx * size_of::<RawFd>()` stays within `data_bytes`; read unaligned
                    // in case a platform aligns `CMSG_DATA` less strictly than `RawFd`.
                    let raw_fd = unsafe {
                        std::ptr::read_unaligned(
                            data_ptr
                                .add(idx * std::mem::size_of::<RawFd>())
                                .cast::<RawFd>(),
                        )
                    };
                    #[cfg(not(target_os = "linux"))]
                    {
                        // macOS lacks `MSG_CMSG_CLOEXEC`: enforce `FD_CLOEXEC` immediately.
                        // SAFETY: `raw_fd` was just installed in this process by `recvmsg`.
                        let _ = unsafe { libc::fcntl(raw_fd, libc::F_SETFD, libc::FD_CLOEXEC) };
                    }
                    // SAFETY: `raw_fd` was installed in our process by the kernel for this message.
                    owned_fds.push(unsafe { OwnedFd::from_raw_fd(raw_fd) });
                }
            }
            // SAFETY: advancing to the next control header within `msg`.
            cmsg = unsafe { libc::CMSG_NXTHDR(&msg, cmsg) };
        }
    }

    if (msg.msg_flags & libc::MSG_CTRUNC) != 0 {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "SCM_RIGHTS control data truncated (MSG_CTRUNC)",
        ));
    }
    Ok((n, owned_fds))
}

/// Send a split `(ctrl_fd, data_fd)` `UnixStream` pair together with `reply` bytes (for
/// `<bus_dir>/data.sock` `paired_control = true` handoffs), looping on partial `sendmsg` writes
/// so all `reply` bytes are delivered without re-sending ancillary descriptors.
///
/// # Errors
/// Propagates any error from [`send_with_fds`] or returns [`io::ErrorKind::WriteZero`] if the
/// socket stops accepting bytes before `reply` completes.
pub fn send_split_pair(
    stream: &UnixStream,
    reply: &[u8],
    ctrl: &UnixStream,
    data: &UnixStream,
) -> io::Result<usize> {
    let fds = [ctrl.as_fd(), data.as_fd()];
    let mut written = send_with_fds(stream, reply, &fds)?;
    if written == 0 && !reply.is_empty() {
        return Err(io::Error::new(
            io::ErrorKind::WriteZero,
            "send_split_pair wrote 0 bytes",
        ));
    }
    while written < reply.len() {
        let n = send_with_fds(stream, &reply[written..], &[])?;
        if n == 0 {
            return Err(io::Error::new(
                io::ErrorKind::WriteZero,
                "send_split_pair wrote 0 trailing bytes",
            ));
        }
        written += n;
    }
    Ok(written)
}

/// Receive a split `(ctrl_fd, data_fd)` `UnixStream` pair together with its reply bytes from
/// `<bus_dir>/data.sock`.
///
/// # Errors
/// Returns an error if `recv_with_fds` fails, the peer closed before sending, or fewer/more than
/// 2 FDs were attached.
pub fn recv_split_pair(
    stream: &UnixStream,
    reply_buf: &mut [u8],
) -> io::Result<(usize, UnixStream, UnixStream)> {
    let (n, mut fds) = recv_with_fds(stream, reply_buf, 2)?;
    if n == 0 {
        return Err(io::Error::new(
            io::ErrorKind::UnexpectedEof,
            "peer closed before delivering split (ctrl_fd, data_fd) pair",
        ));
    }
    if fds.len() != 2 {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!(
                "expected exactly 2 fds (ctrl_fd, data_fd), received {}",
                fds.len()
            ),
        ));
    }
    let data_fd = fds.pop().expect("len checked == 2");
    let ctrl_fd = fds.pop().expect("len checked == 2");
    Ok((n, UnixStream::from(ctrl_fd), UnixStream::from(data_fd)))
}

#[cfg(test)]
mod tests {
    use std::io::{Read as _, Write as _};

    use super::*;

    #[test]
    fn scm_rights_split_ctrl_and_data_fd_roundtrip() {
        let (server_sock, client_sock) = UnixStream::pair().expect("control pair");
        let (mut ctrl_peer, ctrl_send) = UnixStream::pair().expect("ctrl pair");
        let (mut data_peer, data_send) = UnixStream::pair().expect("data pair");

        let reply = br#"{"ok":true,"mode":"latest_wins","paired_control":true}"#;
        let sent = send_split_pair(&server_sock, reply, &ctrl_send, &data_send).expect("send pair");
        assert_eq!(sent, reply.len());
        drop(ctrl_send);
        drop(data_send);

        let mut buf = [0u8; 256];
        let (n, mut ctrl_recv, mut data_recv) =
            recv_split_pair(&client_sock, &mut buf).expect("recv pair");
        assert_eq!(&buf[..n], reply);

        // Verify FD_CLOEXEC is set on both received descriptors.
        for fd in [ctrl_recv.as_raw_fd(), data_recv.as_raw_fd()] {
            // SAFETY: querying flags on a valid owned socket descriptor.
            let flags = unsafe { libc::fcntl(fd, libc::F_GETFD) };
            assert!(flags >= 0, "F_GETFD failed");
            assert_ne!(flags & libc::FD_CLOEXEC, 0, "received fd must be CLOEXEC");
        }

        // Verify ctrl_fd and data_fd are independent live bidirectional streams.
        ctrl_peer.write_all(b"CTRL_HELLO").expect("write ctrl");
        data_peer.write_all(b"DATA_FRAME").expect("write data");

        let mut cbuf = [0u8; 10];
        let mut dbuf = [0u8; 10];
        ctrl_recv.read_exact(&mut cbuf).expect("read ctrl");
        data_recv.read_exact(&mut dbuf).expect("read data");
        assert_eq!(&cbuf, b"CTRL_HELLO");
        assert_eq!(&dbuf, b"DATA_FRAME");

        ctrl_recv.write_all(b"PLI_ACK").expect("reply ctrl");
        let mut ack = [0u8; 7];
        ctrl_peer.read_exact(&mut ack).expect("read ack");
        assert_eq!(&ack, b"PLI_ACK");
    }

    #[test]
    fn scm_rights_rejects_empty_payload_with_fds_and_excess_fds() {
        let (a, b) = UnixStream::pair().expect("pair");
        let (x, _y) = UnixStream::pair().expect("fd");
        let err = send_with_fds(&a, &[], &[x.as_fd()]).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::InvalidInput);

        let too_many = vec![x.as_fd(); MAX_PASS_FDS + 1];
        let err = send_with_fds(&a, b"x", &too_many).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::InvalidInput);

        let mut buf = [0u8; 8];
        let err = recv_with_fds(&b, &mut buf, MAX_PASS_FDS + 1).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::InvalidInput);

        let err = recv_with_fds(&b, &mut [], 1).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::InvalidInput);
    }

    #[test]
    fn scm_rights_zero_fds_roundtrips_payload_cleanly() {
        let (a, b) = UnixStream::pair().expect("pair");
        let sent = send_with_fds(&a, b"plain-bytes", &[]).expect("send");
        assert_eq!(sent, 11);
        let mut buf = [0u8; 32];
        let (n, fds) = recv_with_fds(&b, &mut buf, 2).expect("recv");
        assert_eq!(&buf[..n], b"plain-bytes");
        assert!(fds.is_empty());
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn scm_rights_msg_ctrunc_rejects_and_closes_excess_fds() {
        let (a, b) = UnixStream::pair().expect("pair");
        let (x1, _y1) = UnixStream::pair().expect("fd1");
        let (x2, _y2) = UnixStream::pair().expect("fd2");
        let (x3, _y3) = UnixStream::pair().expect("fd3");
        // On 64-bit Linux `CMSG_SPACE(4)` aligns up to 8 bytes (fitting 2 `RawFd`s), so send 3
        // FDs into a `max_fds = 1` receive buffer to guarantee `MSG_CTRUNC`.
        let sent =
            send_with_fds(&a, b"ok", &[x1.as_fd(), x2.as_fd(), x3.as_fd()]).expect("send 3 fds");
        assert_eq!(sent, 2);
        let mut buf = [0u8; 16];
        let err = recv_with_fds(&b, &mut buf, 1).expect_err("3 fds into max_fds=1 must MSG_CTRUNC");
        assert_eq!(err.kind(), io::ErrorKind::InvalidData);
        assert!(err.to_string().contains("MSG_CTRUNC"), "{err}");

        // `max_fds = 0` with attached FDs also returns InvalidData (MSG_CTRUNC) cleanly.
        assert_eq!(
            send_with_fds(&a, b"no", &[x1.as_fd(), x2.as_fd()]).expect("send 2 fds"),
            2
        );
        let err0 =
            recv_with_fds(&b, &mut buf, 0).expect_err("2 fds into max_fds=0 must MSG_CTRUNC");
        assert_eq!(err0.kind(), io::ErrorKind::InvalidData);
        assert!(err0.to_string().contains("MSG_CTRUNC"), "{err0}");
    }
}
