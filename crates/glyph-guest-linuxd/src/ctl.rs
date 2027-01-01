//! Guest-listens control sideband (`AF_VSOCK :5000` in VM mode, or `--control-unix` standalone)
//! using [`glyph_appbox_ctl`] framing and message schemas.
//!
//! Control connections use inverted ownership: the guest listens, and the host dials on boot,
//! after snapshot restore, or on reconnect. Every accepted connection starts a fresh epoch and
//! supersedes any stale previous connection without keepalive timers.
use std::path::PathBuf;

/// Where the control sideband listens for host connections.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum CtlSource {
    /// Listen on `AF_VSOCK` `VMADDR_CID_ANY:port` (VM / PID-1 mode, port 5000).
    Vsock { port: u32 },
    /// Listen on a Unix domain socket path (standalone mode and real-socket integration tests).
    Unix(PathBuf),
}

#[cfg(target_os = "linux")]
mod linux {
    use std::ffi::CString;
    use std::io::{self, Read, Write};
    use std::net::Shutdown;
    use std::os::fd::AsRawFd;
    use std::os::unix::net::UnixStream;
    use std::path::{Path, PathBuf};
    use std::process::Command;
    use std::sync::Arc;

    use glyph_appbox_ctl::{read_message, CtlMessage, VsockListener, VsockStream, VMADDR_CID_ANY};

    use super::CtlSource;
    use crate::transport::bind_listener;

    /// Linux `<linux/random.h>` `RNDADDENTROPY = _IOW('R', 0x03, int[2])`.
    const RNDADDENTROPY: libc::Ioctl = 0x4008_5203_u32 as libc::Ioctl;

    #[repr(C)]
    struct RandPoolInfo32 {
        entropy_count: libc::c_int,
        buf_size: libc::c_int,
        buf: [u8; 32],
    }

    /// Connected host control stream on `:5000` (vsock in VM mode, Unix socket in standalone/tests).
    pub enum CtlStream {
        Vsock(VsockStream),
        Unix(UnixStream),
    }

    impl CtlStream {
        pub fn try_clone(&self) -> io::Result<Self> {
            match self {
                Self::Vsock(s) => s.try_clone().map(Self::Vsock),
                Self::Unix(s) => s.try_clone().map(Self::Unix),
            }
        }

        pub fn shutdown_both(&self) {
            match self {
                Self::Vsock(s) => {
                    let _ = s.shutdown_both();
                }
                Self::Unix(s) => {
                    let _ = s.shutdown(Shutdown::Both);
                }
            }
        }
    }

    impl Read for CtlStream {
        fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
            match self {
                Self::Vsock(s) => s.read(buf),
                Self::Unix(s) => s.read(buf),
            }
        }
    }

    impl Write for CtlStream {
        fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
            match self {
                Self::Vsock(s) => s.write(buf),
                Self::Unix(s) => s.write(buf),
            }
        }

        fn flush(&mut self) -> io::Result<()> {
            match self {
                Self::Vsock(s) => s.flush(),
                Self::Unix(s) => s.flush(),
            }
        }
    }

    /// Events delivered from the control accept/reader threads into the daemon loop.
    pub enum CtlAcceptEvent {
        Connected(u64, CtlStream),
        Message(u64, CtlMessage),
        Disconnected(u64, String),
    }

    enum BoundCtlListener {
        Vsock(VsockListener),
        Unix(std::os::unix::net::UnixListener),
    }

    impl BoundCtlListener {
        fn accept(&self) -> io::Result<CtlStream> {
            match self {
                Self::Vsock(l) => l.accept().map(|(s, _)| CtlStream::Vsock(s)),
                Self::Unix(l) => l.accept().map(|(s, _)| CtlStream::Unix(s)),
            }
        }
    }

    /// Bind the control listener and spawn its accept loop (plus per-connection reader threads).
    ///
    /// Returns the bound Unix socket path when `source` is [`CtlSource::Unix`].
    ///
    /// # Errors
    /// When binding the listener or spawning the accept thread fails.
    pub fn bind_and_spawn_accept(
        source: &CtlSource,
        emit: Arc<dyn Fn(CtlAcceptEvent) -> bool + Send + Sync>,
    ) -> Result<Option<PathBuf>, String> {
        let (listener, bound_path) = match source {
            CtlSource::Vsock { port } => {
                let l = VsockListener::bind(VMADDR_CID_ANY, *port)
                    .map_err(|e| format!("bind control vsock :{port}: {e}"))?;
                (BoundCtlListener::Vsock(l), None)
            }
            CtlSource::Unix(path) => {
                let l = bind_listener(path)?;
                (BoundCtlListener::Unix(l), Some(path.clone()))
            }
        };

        std::thread::Builder::new()
            .name("guest-ctl-accept".into())
            .spawn(move || {
                let mut next_epoch: u64 = 1;
                loop {
                    match listener.accept() {
                        Ok(stream) => {
                            let epoch = next_epoch;
                            next_epoch = next_epoch.wrapping_add(1).max(1);
                            let reader = match stream.try_clone() {
                                Ok(r) => r,
                                Err(e) => {
                                    eprintln!("glyph-guest-linuxd: clone control stream: {e}");
                                    continue;
                                }
                            };
                            if !emit(CtlAcceptEvent::Connected(epoch, stream)) {
                                return;
                            }
                            let read_emit = Arc::clone(&emit);
                            let _ = std::thread::Builder::new()
                                .name(format!("guest-ctl-read-{epoch}"))
                                .spawn(move || {
                                    let mut reader = reader;
                                    loop {
                                        match read_message(&mut reader) {
                                            Ok(msg) => {
                                                if !read_emit(CtlAcceptEvent::Message(epoch, msg)) {
                                                    return;
                                                }
                                            }
                                            Err(e) => {
                                                let _ = read_emit(CtlAcceptEvent::Disconnected(
                                                    epoch,
                                                    e.to_string(),
                                                ));
                                                return;
                                            }
                                        }
                                    }
                                });
                        }
                        Err(e) => {
                            eprintln!("glyph-guest-linuxd: control accept: {e}");
                        }
                    }
                }
            })
            .map_err(|e| format!("control accept thread: {e}"))?;

        Ok(bound_path)
    }

    /// Set guest `CLOCK_REALTIME` from `unix_ns` and credit 32 bytes of host entropy to the
    /// kernel RNG (best-effort with diagnostics when running unprivileged).
    pub fn apply_epoch_clock_and_entropy(unix_ns: u64, entropy: &[u8; 32]) {
        if unix_ns > 0 {
            let ts = libc::timespec {
                tv_sec: (unix_ns / 1_000_000_000) as i64,
                tv_nsec: (unix_ns % 1_000_000_000) as libc::c_long,
            };
            // SAFETY: `ts` is a valid initialized `timespec` for `CLOCK_REALTIME`.
            let rc = unsafe { libc::clock_settime(libc::CLOCK_REALTIME, &raw const ts) };
            if rc != 0 {
                eprintln!(
                    "glyph-guest-linuxd: clock_settime({unix_ns}): {}",
                    io::Error::last_os_error()
                );
            }
        }
        credit_kernel_entropy(entropy);
    }

    fn credit_kernel_entropy(entropy: &[u8; 32]) {
        let Ok(mut f) = std::fs::OpenOptions::new().write(true).open("/dev/urandom") else {
            return;
        };
        let info = RandPoolInfo32 {
            entropy_count: (entropy.len() * 8) as libc::c_int,
            buf_size: entropy.len() as libc::c_int,
            buf: *entropy,
        };
        // SAFETY: `f` is an open `/dev/urandom` descriptor and `info` matches `struct rand_pool_info`.
        let rc = unsafe { libc::ioctl(f.as_raw_fd(), RNDADDENTROPY, &raw const info) };
        if rc != 0 {
            let err = io::Error::last_os_error();
            let _ = f.write_all(entropy);
            eprintln!("glyph-guest-linuxd: RNDADDENTROPY fallback write ({err})");
        }
    }

    /// Mount `device` as `ext4` onto `mountpoint` (idempotent on `EBUSY`) and launch Rosetta's
    /// AOT translation daemon (`rosettad`) with its cache on the mounted overlay when present.
    ///
    /// # Errors
    /// When `device` or `mountpoint` is invalid, creating `mountpoint` fails, or `mount(2)` fails.
    pub fn mount_overlay_ext4(
        device: &str,
        mountpoint: &str,
        rosettad_started: &mut bool,
    ) -> Result<(), String> {
        if device.is_empty() || mountpoint.is_empty() {
            return Err("mount_overlay requires non-empty device and mountpoint".to_owned());
        }
        std::fs::create_dir_all(mountpoint).map_err(|e| format!("mkdir {mountpoint}: {e}"))?;
        let src = CString::new(device).map_err(|_| format!("device {device:?} contains NUL"))?;
        let dst = CString::new(mountpoint)
            .map_err(|_| format!("mountpoint {mountpoint:?} contains NUL"))?;
        let fs = CString::new("ext4").expect("static fstype");
        // SAFETY: all pointers are live NUL-terminated C strings; data is NULL.
        let rc =
            unsafe { libc::mount(src.as_ptr(), dst.as_ptr(), fs.as_ptr(), 0, std::ptr::null()) };
        if rc != 0 {
            let err = io::Error::last_os_error();
            if err.raw_os_error() != Some(libc::EBUSY) {
                return Err(format!("mount {device} (ext4) on {mountpoint}: {err}"));
            }
        }
        if !*rosettad_started && Path::new("/mnt/rosetta/rosettad").exists() {
            let cache_dir = Path::new(mountpoint).join("rosetta-cache");
            let _ = std::fs::create_dir_all(&cache_dir);
            let _ = std::fs::create_dir_all("/run/rosettad");
            match Command::new("/mnt/rosetta/rosettad")
                .arg("daemon")
                .arg(&cache_dir)
                .spawn()
            {
                Ok(_) => *rosettad_started = true,
                Err(e) => eprintln!("glyph-guest-linuxd: start rosettad: {e}"),
            }
        }
        Ok(())
    }

    /// Flush filesystems and cleanly unmount any overlays mounted during this session.
    pub fn unmount_overlays_and_sync(mountpoints: &[String]) {
        // SAFETY: `sync(2)` takes no arguments.
        unsafe { libc::sync() };
        for mp in mountpoints.iter().rev() {
            if let Ok(dst) = CString::new(mp.as_str()) {
                // SAFETY: `dst` is a valid NUL-terminated mountpoint path.
                let rc = unsafe { libc::umount2(dst.as_ptr(), 0) };
                if rc != 0 {
                    eprintln!(
                        "glyph-guest-linuxd: umount2({mp}): {}",
                        io::Error::last_os_error()
                    );
                }
            }
        }
        // SAFETY: `sync(2)` takes no arguments.
        unsafe { libc::sync() };
    }

    /// Deliver `signal` to a guest application PID (never PID 0, PID 1, or negative PIDs).
    ///
    /// # Errors
    /// When `pid` is invalid or `kill(2)` fails.
    pub fn kill_pid(pid: u32, signal: i32) -> Result<(), String> {
        if pid <= 1 || pid > i32::MAX as u32 {
            return Err(format!("refusing to signal invalid pid {pid}"));
        }
        // SAFETY: `pid` is a validated positive `pid_t` > 1.
        let rc = unsafe { libc::kill(pid as libc::pid_t, signal) };
        if rc == 0 {
            Ok(())
        } else {
            Err(format!(
                "kill({pid}, {signal}): {}",
                io::Error::last_os_error()
            ))
        }
    }

    /// Decode a POSIX `waitpid(2)` status into a shell-style exit code (`128 + sig` on signal).
    #[must_use]
    pub fn decode_wait_status(status: i32) -> i32 {
        if libc::WIFEXITED(status) {
            libc::WEXITSTATUS(status)
        } else if libc::WIFSIGNALED(status) {
            128 + libc::WTERMSIG(status)
        } else {
            status
        }
    }

    #[cfg(test)]
    mod tests {
        use super::*;

        #[test]
        fn rand_pool_info_and_wait_status_helpers_match_linux_abi() {
            assert_eq!(std::mem::size_of::<RandPoolInfo32>(), 40);
            assert_eq!(RNDADDENTROPY as u32, 0x4008_5203);
            assert_eq!(decode_wait_status(7 << 8), 7);
            assert_eq!(decode_wait_status(9), 137);
        }

        #[test]
        fn kill_pid_refuses_pid_zero_one_and_overflow() {
            assert!(kill_pid(0, libc::SIGTERM).is_err());
            assert!(kill_pid(1, libc::SIGTERM).is_err());
            assert!(kill_pid(u32::MAX, libc::SIGTERM).is_err());
        }
    }
}

#[cfg(target_os = "linux")]
pub use linux::{
    apply_epoch_clock_and_entropy, bind_and_spawn_accept, decode_wait_status, kill_pid,
    mount_overlay_ext4, unmount_overlays_and_sync, CtlAcceptEvent, CtlStream,
};
