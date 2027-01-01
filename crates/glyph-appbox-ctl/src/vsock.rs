//! ABI-safe `AF_VSOCK` `sockaddr_vm` representations and Unix `AF_VSOCK` socket wrappers.
//!
//! macOS (`<sys/vsock.h>`) defines a 12-byte packed `struct sockaddr_vm` starting with
//! `svm_len: u8` and `svm_family: u8`. Linux (`<linux/vm_sockets.h>`) defines a 16-byte
//! `struct sockaddr_vm` starting with `svm_family: u16` and ending with `svm_flags` + 3 zero
//! padding bytes. Both ABI layouts are defined and verified here so cross-platform tests check
//! both platforms regardless of build host.

/// Address family for VirtIO sockets (`AF_VSOCK` is 40 on both macOS and Linux).
pub const AF_VSOCK: i32 = 40;

/// Wildcard context ID (`VMADDR_CID_ANY`).
pub const VMADDR_CID_ANY: u32 = u32::MAX;

/// Hypervisor context ID (`VMADDR_CID_HYPERVISOR`).
pub const VMADDR_CID_HYPERVISOR: u32 = 0;

/// Reserved local loopback context ID (`VMADDR_CID_RESERVED`).
pub const VMADDR_CID_RESERVED: u32 = 1;

/// Host context ID (`VMADDR_CID_HOST`).
pub const VMADDR_CID_HOST: u32 = 2;

/// Wildcard port number (`VMADDR_PORT_ANY`).
pub const VMADDR_PORT_ANY: u32 = u32::MAX;

/// macOS `<sys/vsock.h>` `struct sockaddr_vm` (12 bytes, `__attribute__((__packed__))`).
#[repr(C, packed)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct MacOsSockAddrVm {
    pub svm_len: u8,
    pub svm_family: u8,
    pub svm_reserved1: u16,
    pub svm_port: u32,
    pub svm_cid: u32,
}

impl MacOsSockAddrVm {
    /// Construct a macOS `sockaddr_vm` targeting `(cid, port)`.
    #[must_use]
    pub const fn new(cid: u32, port: u32) -> Self {
        Self {
            svm_len: core::mem::size_of::<Self>() as u8,
            svm_family: AF_VSOCK as u8,
            svm_reserved1: 0,
            svm_port: port,
            svm_cid: cid,
        }
    }

    /// Return the context ID (copied out of the packed struct safely).
    #[must_use]
    pub const fn cid(&self) -> u32 {
        self.svm_cid
    }

    /// Return the port number (copied out of the packed struct safely).
    #[must_use]
    pub const fn port(&self) -> u32 {
        self.svm_port
    }
}

/// Linux `<linux/vm_sockets.h>` `struct sockaddr_vm` (16 bytes, naturally aligned).
#[repr(C)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct LinuxSockAddrVm {
    pub svm_family: u16,
    pub svm_reserved1: u16,
    pub svm_port: u32,
    pub svm_cid: u32,
    pub svm_flags: u8,
    pub svm_zero: [u8; 3],
}

impl LinuxSockAddrVm {
    /// Construct a Linux `sockaddr_vm` targeting `(cid, port)`.
    #[must_use]
    pub const fn new(cid: u32, port: u32) -> Self {
        Self {
            svm_family: AF_VSOCK as u16,
            svm_reserved1: 0,
            svm_port: port,
            svm_cid: cid,
            svm_flags: 0,
            svm_zero: [0; 3],
        }
    }

    /// Return the context ID.
    #[must_use]
    pub const fn cid(&self) -> u32 {
        self.svm_cid
    }

    /// Return the port number.
    #[must_use]
    pub const fn port(&self) -> u32 {
        self.svm_port
    }
}

/// Platform-native `sockaddr_vm` alias for the current target OS.
#[cfg(target_os = "macos")]
pub type SockAddrVm = MacOsSockAddrVm;

/// Platform-native `sockaddr_vm` alias for the current target OS.
#[cfg(target_os = "linux")]
pub type SockAddrVm = LinuxSockAddrVm;

#[cfg(any(target_os = "macos", target_os = "linux"))]
mod native {
    use std::io::{self, Read, Write};
    use std::os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd};
    use std::time::Duration;

    use super::{SockAddrVm, AF_VSOCK};

    fn set_cloexec(fd: RawFd) -> io::Result<()> {
        // SAFETY: `fd` is a valid open file descriptor created by `socket` or `accept`.
        let flags = unsafe { libc::fcntl(fd, libc::F_GETFD) };
        if flags < 0 {
            return Err(io::Error::last_os_error());
        }
        // SAFETY: `fd` is valid and `FD_CLOEXEC` is a valid descriptor flag.
        if unsafe { libc::fcntl(fd, libc::F_SETFD, flags | libc::FD_CLOEXEC) } < 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(())
    }

    fn open_vsock_fd() -> io::Result<OwnedFd> {
        // SAFETY: `socket(AF_VSOCK, SOCK_STREAM, 0)` has no pointer arguments.
        let fd = unsafe { libc::socket(AF_VSOCK, libc::SOCK_STREAM, 0) };
        if fd < 0 {
            return Err(io::Error::last_os_error());
        }
        // SAFETY: `fd` was just returned by `socket(2)` with unique ownership.
        let owned = unsafe { OwnedFd::from_raw_fd(fd) };
        set_cloexec(owned.as_raw_fd())?;
        #[cfg(target_os = "macos")]
        {
            let one: libc::c_int = 1;
            // SAFETY: `owned` is a valid socket fd and `one` is a valid `c_int` pointer.
            let _ = unsafe {
                libc::setsockopt(
                    owned.as_raw_fd(),
                    libc::SOL_SOCKET,
                    libc::SO_NOSIGPIPE,
                    (&raw const one).cast(),
                    core::mem::size_of::<libc::c_int>() as libc::socklen_t,
                )
            };
        }
        Ok(owned)
    }

    /// Connected `AF_VSOCK` stream socket (used natively by Linux and macOS guests).
    #[derive(Debug)]
    pub struct VsockStream {
        fd: OwnedFd,
    }

    impl VsockStream {
        /// Connect to `(cid, port)` over `AF_VSOCK`.
        pub fn connect(cid: u32, port: u32) -> io::Result<Self> {
            let owned = open_vsock_fd()?;
            let addr = SockAddrVm::new(cid, port);
            // SAFETY: `owned` is a valid open `AF_VSOCK` socket and `addr` has the exact native
            // `struct sockaddr_vm` layout and length.
            let rc = unsafe {
                libc::connect(
                    owned.as_raw_fd(),
                    (&raw const addr).cast::<libc::sockaddr>(),
                    core::mem::size_of::<SockAddrVm>() as libc::socklen_t,
                )
            };
            if rc < 0 {
                return Err(io::Error::last_os_error());
            }
            Ok(Self { fd: owned })
        }

        /// Duplicate the underlying socket descriptor for split reader/writer threads.
        pub fn try_clone(&self) -> io::Result<Self> {
            self.fd.try_clone().map(|fd| Self { fd })
        }

        /// Half-close the write side (`SHUT_WR`).
        pub fn shutdown_write(&self) -> io::Result<()> {
            // SAFETY: `self.fd` is a valid open socket fd.
            if unsafe { libc::shutdown(self.fd.as_raw_fd(), libc::SHUT_WR) } < 0 {
                return Err(io::Error::last_os_error());
            }
            Ok(())
        }

        /// Close both directions (`SHUT_RDWR`) to wake any blocked reader/writer.
        pub fn shutdown_both(&self) -> io::Result<()> {
            // SAFETY: `self.fd` is a valid open socket fd.
            if unsafe { libc::shutdown(self.fd.as_raw_fd(), libc::SHUT_RDWR) } < 0 {
                return Err(io::Error::last_os_error());
            }
            Ok(())
        }

        /// Configure `SO_SNDTIMEO` on the vsock descriptor.
        pub fn set_write_timeout(&self, dur: Option<Duration>) -> io::Result<()> {
            let tv = match dur {
                Some(d) => {
                    if d.is_zero() {
                        return Err(io::Error::new(
                            io::ErrorKind::InvalidInput,
                            "socket timeout cannot be zero",
                        ));
                    }
                    libc::timeval {
                        tv_sec: i64::try_from(d.as_secs()).unwrap_or(i64::MAX),
                        tv_usec: d.subsec_micros() as _,
                    }
                }
                None => libc::timeval {
                    tv_sec: 0,
                    tv_usec: 0,
                },
            };
            // SAFETY: `self.fd` is a valid open socket and `tv` is an initialized `timeval`.
            if unsafe {
                libc::setsockopt(
                    self.fd.as_raw_fd(),
                    libc::SOL_SOCKET,
                    libc::SO_SNDTIMEO,
                    (&raw const tv).cast(),
                    core::mem::size_of::<libc::timeval>() as libc::socklen_t,
                )
            } < 0
            {
                return Err(io::Error::last_os_error());
            }
            Ok(())
        }
    }

    impl AsRawFd for VsockStream {
        fn as_raw_fd(&self) -> RawFd {
            self.fd.as_raw_fd()
        }
    }

    impl Read for VsockStream {
        fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
            loop {
                // SAFETY: `self.fd` is valid and `buf` is writable for `buf.len()` bytes.
                let n =
                    unsafe { libc::read(self.fd.as_raw_fd(), buf.as_mut_ptr().cast(), buf.len()) };
                if n < 0 {
                    let err = io::Error::last_os_error();
                    if err.kind() == io::ErrorKind::Interrupted {
                        continue;
                    }
                    return Err(err);
                }
                return Ok(n as usize);
            }
        }
    }

    impl Write for VsockStream {
        fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
            loop {
                // SAFETY: `self.fd` is valid and `buf` is readable for `buf.len()` bytes.
                let n = unsafe {
                    #[cfg(target_os = "linux")]
                    {
                        libc::send(
                            self.fd.as_raw_fd(),
                            buf.as_ptr().cast(),
                            buf.len(),
                            libc::MSG_NOSIGNAL,
                        )
                    }
                    #[cfg(target_os = "macos")]
                    {
                        libc::write(self.fd.as_raw_fd(), buf.as_ptr().cast(), buf.len())
                    }
                };
                if n < 0 {
                    let err = io::Error::last_os_error();
                    if err.kind() == io::ErrorKind::Interrupted {
                        continue;
                    }
                    return Err(err);
                }
                return Ok(n as usize);
            }
        }

        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    /// Listening `AF_VSOCK` socket (used by guest daemons listening on port `5000`).
    #[derive(Debug)]
    pub struct VsockListener {
        fd: OwnedFd,
    }

    impl VsockListener {
        /// Bind and listen on `(cid, port)` over `AF_VSOCK`.
        pub fn bind(cid: u32, port: u32) -> io::Result<Self> {
            let owned = open_vsock_fd()?;
            let addr = SockAddrVm::new(cid, port);
            // SAFETY: `owned` is a valid `AF_VSOCK` socket and `addr` matches the OS ABI layout.
            let rc = unsafe {
                libc::bind(
                    owned.as_raw_fd(),
                    (&raw const addr).cast::<libc::sockaddr>(),
                    core::mem::size_of::<SockAddrVm>() as libc::socklen_t,
                )
            };
            if rc < 0 {
                return Err(io::Error::last_os_error());
            }
            // SAFETY: `owned` is bound and valid.
            if unsafe { libc::listen(owned.as_raw_fd(), 64) } < 0 {
                return Err(io::Error::last_os_error());
            }
            Ok(Self { fd: owned })
        }

        /// Accept one incoming `AF_VSOCK` connection, returning the stream and peer address.
        pub fn accept(&self) -> io::Result<(VsockStream, SockAddrVm)> {
            let mut peer = SockAddrVm::new(0, 0);
            let mut peer_len = core::mem::size_of::<SockAddrVm>() as libc::socklen_t;
            loop {
                // SAFETY: `self.fd` is a listening socket and `peer`/`peer_len` point to writable
                // storage sized for `SockAddrVm`.
                let fd = unsafe {
                    libc::accept(
                        self.fd.as_raw_fd(),
                        (&raw mut peer).cast::<libc::sockaddr>(),
                        &raw mut peer_len,
                    )
                };
                if fd < 0 {
                    let err = io::Error::last_os_error();
                    if err.kind() == io::ErrorKind::Interrupted {
                        continue;
                    }
                    return Err(err);
                }
                // SAFETY: `fd` was just returned by `accept(2)` with unique ownership.
                let owned = unsafe { OwnedFd::from_raw_fd(fd) };
                set_cloexec(owned.as_raw_fd())?;
                return Ok((VsockStream { fd: owned }, peer));
            }
        }
    }

    impl AsRawFd for VsockListener {
        fn as_raw_fd(&self) -> RawFd {
            self.fd.as_raw_fd()
        }
    }
}

#[cfg(any(target_os = "macos", target_os = "linux"))]
pub use native::{VsockListener, VsockStream};

#[cfg(test)]
mod tests {
    use core::mem::{offset_of, size_of};

    use super::*;

    #[test]
    fn macos_sockaddr_vm_matches_sdk_packed_layout() {
        assert_eq!(size_of::<MacOsSockAddrVm>(), 12);
        assert_eq!(offset_of!(MacOsSockAddrVm, svm_len), 0);
        assert_eq!(offset_of!(MacOsSockAddrVm, svm_family), 1);
        assert_eq!(offset_of!(MacOsSockAddrVm, svm_reserved1), 2);
        assert_eq!(offset_of!(MacOsSockAddrVm, svm_port), 4);
        assert_eq!(offset_of!(MacOsSockAddrVm, svm_cid), 8);

        let addr = MacOsSockAddrVm::new(VMADDR_CID_HOST, 5000);
        assert_eq!(addr.svm_len, 12);
        assert_eq!(addr.svm_family, AF_VSOCK as u8);
        assert_eq!(addr.cid(), VMADDR_CID_HOST);
        assert_eq!(addr.port(), 5000);
    }

    #[test]
    fn linux_sockaddr_vm_matches_kernel_uapi_layout() {
        assert_eq!(size_of::<LinuxSockAddrVm>(), 16);
        assert_eq!(offset_of!(LinuxSockAddrVm, svm_family), 0);
        assert_eq!(offset_of!(LinuxSockAddrVm, svm_reserved1), 2);
        assert_eq!(offset_of!(LinuxSockAddrVm, svm_port), 4);
        assert_eq!(offset_of!(LinuxSockAddrVm, svm_cid), 8);
        assert_eq!(offset_of!(LinuxSockAddrVm, svm_flags), 12);
        assert_eq!(offset_of!(LinuxSockAddrVm, svm_zero), 13);

        let addr = LinuxSockAddrVm::new(VMADDR_CID_ANY, 5000);
        assert_eq!(addr.svm_family, AF_VSOCK as u16);
        assert_eq!(addr.cid(), VMADDR_CID_ANY);
        assert_eq!(addr.port(), 5000);
        assert_eq!(addr.svm_flags, 0);
        assert_eq!(addr.svm_zero, [0, 0, 0]);

        #[cfg(target_os = "linux")]
        {
            assert_eq!(size_of::<LinuxSockAddrVm>(), size_of::<libc::sockaddr_vm>());
            assert_eq!(
                offset_of!(LinuxSockAddrVm, svm_family),
                offset_of!(libc::sockaddr_vm, svm_family)
            );
            assert_eq!(
                offset_of!(LinuxSockAddrVm, svm_port),
                offset_of!(libc::sockaddr_vm, svm_port)
            );
            assert_eq!(
                offset_of!(LinuxSockAddrVm, svm_cid),
                offset_of!(libc::sockaddr_vm, svm_cid)
            );
        }
    }
}
