//! Kernel UID and Unix-domain socket peer-credential verification.

use std::io::{self, ErrorKind};
use std::os::fd::AsRawFd;
use std::os::unix::net::UnixStream;

/// Returns the current process's real user ID (`getuid(2)`).
#[must_use]
pub fn current_uid() -> u32 {
    // SAFETY: POSIX `getuid` takes no arguments, is thread-safe, and cannot fail.
    unsafe { libc::getuid() }
}

/// Returns the current process's effective user ID (`geteuid(2)`).
#[must_use]
pub fn current_euid() -> u32 {
    // SAFETY: POSIX `geteuid` takes no arguments, is thread-safe, and cannot fail.
    unsafe { libc::geteuid() }
}

/// Queries the kernel-authenticated effective UID of the peer connected to `stream`.
///
/// Fails closed with [`ErrorKind::Unsupported`] on Unix targets without a supported peer-credential
/// syscall.
#[cfg(target_os = "linux")]
pub fn peer_uid(stream: &UnixStream) -> io::Result<u32> {
    let mut cred = libc::ucred {
        pid: 0,
        uid: 0,
        gid: 0,
    };
    let mut len = std::mem::size_of::<libc::ucred>() as libc::socklen_t;
    // SAFETY: `stream` owns an open Unix domain socket fd, `cred` is writable storage of
    // `len` bytes, and `len` is validated after `getsockopt` returns 0.
    let rc = unsafe {
        libc::getsockopt(
            stream.as_raw_fd(),
            libc::SOL_SOCKET,
            libc::SO_PEERCRED,
            (&mut cred as *mut libc::ucred).cast::<libc::c_void>(),
            &mut len,
        )
    };
    if rc != 0 {
        return Err(io::Error::last_os_error());
    }
    if len as usize != std::mem::size_of::<libc::ucred>() {
        return Err(io::Error::other("unexpected SO_PEERCRED length"));
    }
    if cred.uid == libc::uid_t::MAX {
        return Err(io::Error::new(
            ErrorKind::NotConnected,
            "SO_PEERCRED returned invalid UID sentinel for unconnected socket",
        ));
    }
    Ok(cred.uid)
}

/// Queries the kernel-authenticated effective UID of the peer connected to `stream`.
#[cfg(any(
    target_os = "macos",
    target_os = "ios",
    target_os = "freebsd",
    target_os = "openbsd",
    target_os = "netbsd",
    target_os = "dragonfly",
))]
pub fn peer_uid(stream: &UnixStream) -> io::Result<u32> {
    let mut euid: libc::uid_t = 0;
    let mut egid: libc::gid_t = 0;
    // SAFETY: `stream` owns an open Unix domain socket fd, and `&mut euid`/`&mut egid` are
    // valid aligned out-pointers for `getpeereid`.
    let rc = unsafe { libc::getpeereid(stream.as_raw_fd(), &mut euid, &mut egid) };
    if rc != 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(euid)
}

/// Fails closed on Unix targets without a supported peer-credential syscall.
#[cfg(not(any(
    target_os = "linux",
    target_os = "macos",
    target_os = "ios",
    target_os = "freebsd",
    target_os = "openbsd",
    target_os = "netbsd",
    target_os = "dragonfly",
)))]
pub fn peer_uid(_stream: &UnixStream) -> io::Result<u32> {
    Err(io::Error::new(
        ErrorKind::Unsupported,
        "peer UID verification is not supported on this platform",
    ))
}

/// Verifies that the peer connected to `stream` belongs to `expected_uid`.
///
/// Returns [`ErrorKind::PermissionDenied`] on mismatch and fails closed if kernel credentials
/// cannot be queried.
pub fn verify_peer_uid(stream: &UnixStream, expected_uid: u32) -> io::Result<()> {
    let actual = peer_uid(stream)?;
    if actual != expected_uid {
        return Err(io::Error::new(
            ErrorKind::PermissionDenied,
            format!("socket peer uid {actual} does not match expected uid {expected_uid}"),
        ));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn peer_uid_matches_current_euid_on_socketpair() {
        let (a, _b) = UnixStream::pair().expect("socketpair");
        let euid = current_euid();
        assert_eq!(peer_uid(&a).expect("peer_uid"), euid);
        assert!(verify_peer_uid(&a, euid).is_ok());

        let foreign = if euid == u32::MAX { 0 } else { euid + 1 };
        let err = verify_peer_uid(&a, foreign).expect_err("foreign uid must fail");
        assert_eq!(err.kind(), ErrorKind::PermissionDenied);
    }
}
