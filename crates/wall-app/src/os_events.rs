//! OS wake and network-change listeners for the wall (zero timers, zero polling).
//!
//! - **Linux:** `AF_NETLINK` `NETLINK_ROUTE` (`RTM_NEWADDR`/`RTM_DELADDR`/`RTM_NEWROUTE`/
//!   `RTM_DELROUTE`) and `systemd-logind` `PrepareForSleep(false)` directly over
//!   `/run/dbus/system_bus_socket` (zero external crates, zero Tokio, zero subprocesses).
//! - **macOS:** IOKit `IORegisterForSystemPower` (`kIOMessageSystemHasPoweredOn`, acknowledging
//!   `CanSystemSleep`/`SystemWillSleep` via `IOAllowPowerChange`) and `Network.framework`
//!   `NWPathMonitor` (skipping the initial snapshot and equal paths via `nw_path_is_equal`).
//!
//! All listeners degrade gracefully with a single `warn` log when unavailable (for example, in
//! containers or restricted sandboxes) and shut down cleanly on [`Drop`].

use std::sync::Arc;

/// Why the host OS triggered an immediate link/fleet probe.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum OsEventReason {
    /// System resumed from sleep / suspend.
    Wake,
    /// Network interfaces, addresses, or routing path changed.
    Network,
}

impl OsEventReason {
    /// Wire `reason` string passed to `Sessions::probe_with_reason` and the bus `mux.sock`
    /// stream-0 `probe` (`"wake"` or `"network"`).
    pub const fn as_probe_str(self) -> &'static str {
        match self {
            Self::Wake => "wake",
            Self::Network => "network",
        }
    }
}

/// Formats a Unix epoch millisecond timestamp as local wall-clock `HH:MM` (falling back to UTC
/// `HH:MM` on non-Unix platforms or out-of-range timestamps).
pub fn format_local_hhmm(epoch_ms: u64) -> String {
    #[cfg(unix)]
    {
        let secs_u64 = epoch_ms / 1_000;
        if let Ok(secs) = libc::time_t::try_from(secs_u64) {
            // SAFETY: `libc::tm` is a plain C struct where all-zero bits are valid.
            let mut tm: libc::tm = unsafe { std::mem::zeroed() };
            // SAFETY: `localtime_r` writes into our stack `tm` and never touches global static state.
            let ptr = unsafe { libc::localtime_r(&secs, &mut tm) };
            if !ptr.is_null() && (0..24).contains(&tm.tm_hour) && (0..60).contains(&tm.tm_min) {
                return format!("{:02}:{:02}", tm.tm_hour, tm.tm_min);
            }
        }
    }
    wall_core::conn::format_utc_hhmm(epoch_ms)
}

/// Active OS wake and network-change listeners owned by the wall window.
/// Dropping this handle signals every listener to exit immediately and joins its thread(s).
pub struct OsEventListeners {
    #[cfg(target_os = "linux")]
    _inner: linux::LinuxListeners,
    #[cfg(target_os = "macos")]
    _inner: macos::MacListeners,
    #[cfg(not(any(target_os = "linux", target_os = "macos")))]
    _inner: (),
}

impl OsEventListeners {
    /// Start platform wake and network-change listeners, invoking `on_event` whenever an OS wake
    /// or network-path transition occurs.
    pub fn start(on_event: Arc<dyn Fn(OsEventReason) + Send + Sync>) -> Self {
        #[cfg(target_os = "linux")]
        {
            Self {
                _inner: linux::LinuxListeners::start(on_event),
            }
        }
        #[cfg(target_os = "macos")]
        {
            Self {
                _inner: macos::MacListeners::start(on_event),
            }
        }
        #[cfg(not(any(target_os = "linux", target_os = "macos")))]
        {
            let _ = on_event;
            Self { _inner: () }
        }
    }
}

// ── Linux: AF_NETLINK NETLINK_ROUTE + systemd-logind PrepareForSleep(false) ───────────────────

#[cfg(target_os = "linux")]
mod linux {
    use std::io::{self, Read as _, Write as _};
    use std::os::fd::{AsRawFd as _, FromRawFd as _, OwnedFd};
    use std::os::unix::net::UnixStream;
    use std::path::Path;
    use std::sync::Arc;
    use std::thread::{self, JoinHandle};

    use super::OsEventReason;

    const NETLINK_BUF_SIZE: usize = 16 * 1024;
    const NLMSG_HDR_LEN: usize = 16;
    const SYSTEM_DBUS_SOCKET: &str = "/run/dbus/system_bus_socket";
    const LOGIND_MATCH_RULE: &str = "type='signal',sender='org.freedesktop.login1',\
        interface='org.freedesktop.login1.Manager',member='PrepareForSleep',\
        path='/org/freedesktop/login1'";
    const MAX_DBUS_MSG_BYTES: usize = 1024 * 1024;

    pub(super) struct LinuxListeners {
        netlink_stop_wr: Option<OwnedFd>,
        netlink_thread: Option<JoinHandle<()>>,
        logind_stop_wr: Option<OwnedFd>,
        logind_thread: Option<JoinHandle<()>>,
    }

    impl LinuxListeners {
        pub(super) fn start(on_event: Arc<dyn Fn(OsEventReason) + Send + Sync>) -> Self {
            let (netlink_stop_wr, netlink_thread) = start_netlink_listener(Arc::clone(&on_event));
            let (logind_stop_wr, logind_thread) =
                start_logind_listener(Path::new(SYSTEM_DBUS_SOCKET), on_event);
            Self {
                netlink_stop_wr,
                netlink_thread,
                logind_stop_wr,
                logind_thread,
            }
        }
    }

    impl Drop for LinuxListeners {
        fn drop(&mut self) {
            // Closing the stop pipe write-ends wakes `poll()` with `POLLHUP` immediately.
            self.netlink_stop_wr.take();
            self.logind_stop_wr.take();
            if let Some(h) = self.netlink_thread.take() {
                let _ = h.join();
            }
            if let Some(h) = self.logind_thread.take() {
                let _ = h.join();
            }
        }
    }

    fn make_stop_pipe() -> io::Result<(OwnedFd, OwnedFd)> {
        let mut fds = [0 as libc::c_int; 2];
        // SAFETY: `pipe2` initializes both descriptors on success.
        if unsafe { libc::pipe2(fds.as_mut_ptr(), libc::O_CLOEXEC | libc::O_NONBLOCK) } < 0 {
            return Err(io::Error::last_os_error());
        }
        // SAFETY: both descriptors are newly created and owned.
        Ok(unsafe { (OwnedFd::from_raw_fd(fds[0]), OwnedFd::from_raw_fd(fds[1])) })
    }

    // ── Netlink route/address listener ─────────────────────────────────────────

    fn open_netlink_route_socket() -> io::Result<OwnedFd> {
        // SAFETY: standard Linux AF_NETLINK socket creation with CLOEXEC and NONBLOCK.
        let raw = unsafe {
            libc::socket(
                libc::AF_NETLINK,
                libc::SOCK_RAW | libc::SOCK_CLOEXEC | libc::SOCK_NONBLOCK,
                libc::NETLINK_ROUTE,
            )
        };
        if raw < 0 {
            return Err(io::Error::last_os_error());
        }
        // SAFETY: `raw` is a freshly created owned descriptor.
        let fd = unsafe { OwnedFd::from_raw_fd(raw) };

        let groups = (libc::RTMGRP_IPV4_IFADDR
            | libc::RTMGRP_IPV6_IFADDR
            | libc::RTMGRP_IPV4_ROUTE
            | libc::RTMGRP_IPV6_ROUTE) as u32;
        // SAFETY: zero-initialized `sockaddr_nl` for `bind`.
        let mut addr: libc::sockaddr_nl = unsafe { std::mem::zeroed() };
        addr.nl_family = libc::AF_NETLINK as libc::sa_family_t;
        addr.nl_pid = 0;
        addr.nl_groups = groups;

        // SAFETY: `addr` is a properly initialized `sockaddr_nl` for `fd`.
        let rc = unsafe {
            libc::bind(
                fd.as_raw_fd(),
                (&addr as *const libc::sockaddr_nl).cast::<libc::sockaddr>(),
                std::mem::size_of::<libc::sockaddr_nl>() as libc::socklen_t,
            )
        };
        if rc < 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(fd)
    }

    fn start_netlink_listener(
        on_event: Arc<dyn Fn(OsEventReason) + Send + Sync>,
    ) -> (Option<OwnedFd>, Option<JoinHandle<()>>) {
        let nl_fd = match open_netlink_route_socket() {
            Ok(fd) => fd,
            Err(e) => {
                log::warn!("wall netlink route listener unavailable ({e}); continuing without it");
                return (None, None);
            }
        };
        let (stop_rd, stop_wr) = match make_stop_pipe() {
            Ok(pair) => pair,
            Err(e) => {
                log::warn!("wall netlink stop pipe failed ({e}); continuing without it");
                return (None, None);
            }
        };
        match thread::Builder::new()
            .name("wall-os-netlink".into())
            .spawn(move || run_netlink_loop(nl_fd, stop_rd, on_event))
        {
            Ok(handle) => {
                log::debug!("listening for Linux NETLINK_ROUTE address and route changes");
                (Some(stop_wr), Some(handle))
            }
            Err(e) => {
                log::warn!("spawning wall netlink listener failed ({e}); continuing without it");
                (None, None)
            }
        }
    }

    fn run_netlink_loop(
        nl_fd: OwnedFd,
        stop_rd: OwnedFd,
        on_event: Arc<dyn Fn(OsEventReason) + Send + Sync>,
    ) {
        let mut buf = vec![0u8; NETLINK_BUF_SIZE];
        loop {
            let mut pfds = [
                libc::pollfd {
                    fd: nl_fd.as_raw_fd(),
                    events: libc::POLLIN,
                    revents: 0,
                },
                libc::pollfd {
                    fd: stop_rd.as_raw_fd(),
                    events: libc::POLLIN,
                    revents: 0,
                },
            ];
            // SAFETY: `pfds` holds two valid open fds.
            let rc = unsafe { libc::poll(pfds.as_mut_ptr(), pfds.len() as libc::nfds_t, -1) };
            if rc < 0 {
                let err = io::Error::last_os_error();
                if err.raw_os_error() == Some(libc::EINTR) {
                    continue;
                }
                log::warn!("wall netlink poll failed ({err}); stopping netlink listener");
                break;
            }
            if pfds[1].revents != 0 {
                break;
            }
            if pfds[0].revents == 0 {
                continue;
            }

            // Drain every immediately queued datagram so a burst produces one coalesced probe.
            let mut changed = false;
            let mut fatal = false;
            loop {
                // SAFETY: reading into `buf` from a valid non-blocking netlink socket.
                let n = unsafe {
                    libc::recv(
                        nl_fd.as_raw_fd(),
                        buf.as_mut_ptr().cast::<libc::c_void>(),
                        buf.len(),
                        libc::MSG_DONTWAIT,
                    )
                };
                if n > 0 {
                    if parse_netlink_changed(&buf[..n as usize]) {
                        changed = true;
                    }
                } else if n == 0 {
                    fatal = true;
                    break;
                } else {
                    let err = io::Error::last_os_error();
                    match err.raw_os_error() {
                        Some(libc::EINTR) => continue,
                        Some(libc::EAGAIN) => break,
                        Some(libc::ENOBUFS) => {
                            changed = true;
                            continue;
                        }
                        _ => {
                            log::warn!("wall netlink recv failed ({err}); stopping listener");
                            fatal = true;
                            break;
                        }
                    }
                }
            }
            if changed {
                on_event(OsEventReason::Network);
            }
            if fatal {
                break;
            }
        }
    }

    pub(super) fn parse_netlink_changed(data: &[u8]) -> bool {
        let mut offset = 0usize;
        while offset + NLMSG_HDR_LEN <= data.len() {
            let hdr = &data[offset..offset + NLMSG_HDR_LEN];
            let nlmsg_len = u32::from_ne_bytes([hdr[0], hdr[1], hdr[2], hdr[3]]) as usize;
            let nlmsg_type = u16::from_ne_bytes([hdr[4], hdr[5]]);
            if nlmsg_len < NLMSG_HDR_LEN || offset.saturating_add(nlmsg_len) > data.len() {
                break;
            }
            if matches!(
                nlmsg_type,
                libc::RTM_NEWADDR | libc::RTM_DELADDR | libc::RTM_NEWROUTE | libc::RTM_DELROUTE
            ) {
                return true;
            }
            let step = (nlmsg_len + 3) & !3;
            if step == 0 {
                break;
            }
            offset = offset.saturating_add(step);
        }
        false
    }

    // ── Pure-std system D-Bus logind PrepareForSleep(false) listener ───────────

    pub(super) fn start_logind_listener(
        socket_path: &Path,
        on_event: Arc<dyn Fn(OsEventReason) + Send + Sync>,
    ) -> (Option<OwnedFd>, Option<JoinHandle<()>>) {
        let (stop_rd, stop_wr) = match make_stop_pipe() {
            Ok(pair) => pair,
            Err(e) => {
                log::warn!("wall logind stop pipe failed ({e}); continuing without it");
                return (None, None);
            }
        };
        let path = socket_path.to_path_buf();
        match thread::Builder::new()
            .name("wall-os-logind".into())
            .spawn(move || {
                // Connect and authenticate off the window thread, polling `stop_rd` alongside the
                // D-Bus socket so Drop tears down immediately even if the bus stalls mid-auth.
                let stream = match dbus_connect_and_subscribe_cancellable(&path, Some(&stop_rd)) {
                    Ok(s) => s,
                    Err(e) => {
                        if e.kind() != io::ErrorKind::Interrupted {
                            log::warn!(
                                "wall logind PrepareForSleep listener unavailable ({e}); continuing without it"
                            );
                        }
                        return;
                    }
                };
                log::debug!("listening for systemd-logind PrepareForSleep(false) wake events");
                run_logind_loop(stream, stop_rd, on_event);
            }) {
            Ok(handle) => (Some(stop_wr), Some(handle)),
            Err(e) => {
                log::warn!("spawning wall logind listener failed ({e}); continuing without it");
                (None, None)
            }
        }
    }

    fn poll_dbus_ready(
        stream: &UnixStream,
        stop_rd: Option<&OwnedFd>,
        events: libc::c_short,
    ) -> io::Result<()> {
        loop {
            let mut pfds = [
                libc::pollfd {
                    fd: stream.as_raw_fd(),
                    events,
                    revents: 0,
                },
                libc::pollfd {
                    fd: stop_rd.map_or(-1, |fd| fd.as_raw_fd()),
                    events: libc::POLLIN,
                    revents: 0,
                },
            ];
            let nfds: libc::nfds_t = if stop_rd.is_some() { 2 } else { 1 };
            let timeout_ms = if stop_rd.is_some() { -1 } else { 5_000 };
            // SAFETY: `pfds[..nfds]` holds valid open fds.
            let rc = unsafe { libc::poll(pfds.as_mut_ptr(), nfds, timeout_ms) };
            if rc < 0 {
                let err = io::Error::last_os_error();
                if err.raw_os_error() == Some(libc::EINTR) {
                    continue;
                }
                return Err(err);
            }
            if rc == 0 {
                return Err(io::Error::new(
                    io::ErrorKind::TimedOut,
                    "timed out waiting for D-Bus handshake",
                ));
            }
            if stop_rd.is_some() && pfds[1].revents != 0 {
                return Err(io::Error::new(
                    io::ErrorKind::Interrupted,
                    "logind listener stopped during handshake",
                ));
            }
            if pfds[0].revents != 0 {
                return Ok(());
            }
        }
    }

    fn write_all_cancellable(
        stream: &mut UnixStream,
        mut data: &[u8],
        stop_rd: Option<&OwnedFd>,
    ) -> io::Result<()> {
        while !data.is_empty() {
            match stream.write(data) {
                Ok(0) => {
                    return Err(io::Error::new(
                        io::ErrorKind::WriteZero,
                        "short write during D-Bus handshake",
                    ));
                }
                Ok(n) => data = &data[n..],
                Err(e) if e.kind() == io::ErrorKind::WouldBlock => {
                    poll_dbus_ready(stream, stop_rd, libc::POLLOUT)?;
                }
                Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                Err(e) => return Err(e),
            }
        }
        Ok(())
    }

    fn read_crlf_line_cancellable(
        stream: &mut UnixStream,
        stop_rd: Option<&OwnedFd>,
    ) -> io::Result<String> {
        let mut line = Vec::with_capacity(64);
        let mut byte = [0u8; 1];
        loop {
            match stream.read(&mut byte) {
                Ok(0) => {
                    return Err(io::Error::new(
                        io::ErrorKind::UnexpectedEof,
                        "EOF during D-Bus auth",
                    ));
                }
                Ok(_) => {
                    line.push(byte[0]);
                    if line.ends_with(b"\r\n") {
                        line.truncate(line.len() - 2);
                        return Ok(String::from_utf8_lossy(&line).into_owned());
                    }
                    if line.len() > 1024 {
                        return Err(io::Error::new(
                            io::ErrorKind::InvalidData,
                            "D-Bus auth line exceeded 1 KiB",
                        ));
                    }
                }
                Err(e) if e.kind() == io::ErrorKind::WouldBlock => {
                    poll_dbus_ready(stream, stop_rd, libc::POLLIN)?;
                }
                Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                Err(e) => return Err(e),
            }
        }
    }

    /// Connects to the system D-Bus Unix socket, completes `AUTH EXTERNAL`, calls `Hello` and
    /// `AddMatch` for `org.freedesktop.login1.Manager.PrepareForSleep`, and returns the
    /// non-blocking stream ready for event-driven `poll()`.
    #[cfg(test)]
    pub(super) fn dbus_connect_and_subscribe(socket_path: &Path) -> io::Result<UnixStream> {
        dbus_connect_and_subscribe_cancellable(socket_path, None)
    }

    fn dbus_connect_and_subscribe_cancellable(
        socket_path: &Path,
        stop_rd: Option<&OwnedFd>,
    ) -> io::Result<UnixStream> {
        let mut stream = UnixStream::connect(socket_path)?;
        stream.set_nonblocking(true)?;

        // SAFETY: `geteuid` is always safe and returns the caller's effective UID.
        let uid = unsafe { libc::geteuid() };
        let uid_hex = encode_ascii_hex(&uid.to_string());
        let auth_cmd = format!("\0AUTH EXTERNAL {uid_hex}\r\n");
        write_all_cancellable(&mut stream, auth_cmd.as_bytes(), stop_rd)?;

        let auth_line = read_crlf_line_cancellable(&mut stream, stop_rd)?;
        if !auth_line.starts_with("OK ") {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                format!("D-Bus EXTERNAL auth rejected: {auth_line}"),
            ));
        }
        write_all_cancellable(&mut stream, b"BEGIN\r\n", stop_rd)?;

        // 1. org.freedesktop.DBus.Hello (required before any other call on the bus).
        let hello = encode_dbus_method_call(
            1,
            "/org/freedesktop/DBus",
            "org.freedesktop.DBus",
            "org.freedesktop.DBus",
            "Hello",
            None,
        );
        write_all_cancellable(&mut stream, &hello, stop_rd)?;

        // 2. org.freedesktop.DBus.AddMatch for PrepareForSleep.
        let add_match = encode_dbus_method_call(
            2,
            "/org/freedesktop/DBus",
            "org.freedesktop.DBus",
            "org.freedesktop.DBus",
            "AddMatch",
            Some(LOGIND_MATCH_RULE),
        );
        write_all_cancellable(&mut stream, &add_match, stop_rd)?;
        Ok(stream)
    }

    fn run_logind_loop(
        mut stream: UnixStream,
        stop_rd: OwnedFd,
        on_event: Arc<dyn Fn(OsEventReason) + Send + Sync>,
    ) {
        let mut buf: Vec<u8> = Vec::with_capacity(4096);
        let mut chunk = [0u8; 4096];
        loop {
            let mut pfds = [
                libc::pollfd {
                    fd: stream.as_raw_fd(),
                    events: libc::POLLIN,
                    revents: 0,
                },
                libc::pollfd {
                    fd: stop_rd.as_raw_fd(),
                    events: libc::POLLIN,
                    revents: 0,
                },
            ];
            // SAFETY: `pfds` holds two valid open fds.
            let rc = unsafe { libc::poll(pfds.as_mut_ptr(), pfds.len() as libc::nfds_t, -1) };
            if rc < 0 {
                let err = io::Error::last_os_error();
                if err.raw_os_error() == Some(libc::EINTR) {
                    continue;
                }
                log::warn!("wall logind poll failed ({err}); stopping listener");
                break;
            }
            if pfds[1].revents != 0 {
                break;
            }
            if pfds[0].revents == 0 {
                continue;
            }

            let mut eof = false;
            loop {
                match stream.read(&mut chunk) {
                    Ok(0) => {
                        eof = true;
                        break;
                    }
                    Ok(n) => buf.extend_from_slice(&chunk[..n]),
                    Err(e) if e.kind() == io::ErrorKind::WouldBlock => break,
                    Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                    Err(e) => {
                        log::warn!("wall logind D-Bus read failed ({e}); stopping listener");
                        eof = true;
                        break;
                    }
                }
            }

            // Drain all complete D-Bus messages from `buf`.
            let mut woke = false;
            let mut fatal = false;
            loop {
                match try_parse_dbus_message(&buf) {
                    DbusParse::NeedMore => break,
                    DbusParse::Malformed => {
                        log::warn!("wall logind received malformed D-Bus frame; stopping listener");
                        fatal = true;
                        break;
                    }
                    DbusParse::Message { consumed, wake } => {
                        buf.drain(..consumed);
                        if wake {
                            woke = true;
                        }
                    }
                }
            }
            if woke {
                on_event(OsEventReason::Wake);
            }
            if eof || fatal {
                break;
            }
        }
    }

    fn encode_ascii_hex(s: &str) -> String {
        let mut out = String::with_capacity(s.len() * 2);
        for b in s.bytes() {
            out.push_str(&format!("{b:02x}"));
        }
        out
    }

    #[inline]
    fn align_up(len: usize, align: usize) -> usize {
        (len + (align - 1)) & !(align - 1)
    }

    fn push_pad(buf: &mut Vec<u8>, align: usize) {
        let next = align_up(buf.len(), align);
        buf.resize(next, 0);
    }

    fn push_dbus_field_str(fields: &mut Vec<u8>, code: u8, sig_byte: u8, value: &str) {
        push_pad(fields, 8);
        fields.push(code);
        fields.push(1); // variant signature length
        fields.push(sig_byte);
        fields.push(0);
        push_pad(fields, 4);
        let bytes = value.as_bytes();
        fields.extend_from_slice(&(bytes.len() as u32).to_le_bytes());
        fields.extend_from_slice(bytes);
        fields.push(0);
    }

    fn push_dbus_field_sig(fields: &mut Vec<u8>, code: u8, sig: &str) {
        push_pad(fields, 8);
        fields.push(code);
        fields.push(1);
        fields.push(b'g');
        fields.push(0);
        let bytes = sig.as_bytes();
        fields.push(bytes.len() as u8);
        fields.extend_from_slice(bytes);
        fields.push(0);
    }

    /// Encodes a little-endian D-Bus `METHOD_CALL` with an optional single string (`"s"`) argument.
    pub(super) fn encode_dbus_method_call(
        serial: u32,
        path: &str,
        interface: &str,
        destination: &str,
        member: &str,
        string_arg: Option<&str>,
    ) -> Vec<u8> {
        let mut body = Vec::new();
        if let Some(arg) = string_arg {
            let bytes = arg.as_bytes();
            body.extend_from_slice(&(bytes.len() as u32).to_le_bytes());
            body.extend_from_slice(bytes);
            body.push(0);
        }

        let mut fields = Vec::new();
        push_dbus_field_str(&mut fields, 1, b'o', path);
        push_dbus_field_str(&mut fields, 2, b's', interface);
        push_dbus_field_str(&mut fields, 3, b's', member);
        push_dbus_field_str(&mut fields, 6, b's', destination);
        if string_arg.is_some() {
            push_dbus_field_sig(&mut fields, 8, "s");
        }

        let mut msg = Vec::with_capacity(16 + fields.len() + 8 + body.len());
        msg.push(b'l'); // little-endian
        msg.push(1); // METHOD_CALL
        msg.push(0); // flags
        msg.push(1); // protocol version 1
        msg.extend_from_slice(&(body.len() as u32).to_le_bytes());
        msg.extend_from_slice(&serial.to_le_bytes());
        msg.extend_from_slice(&(fields.len() as u32).to_le_bytes());
        msg.extend_from_slice(&fields);
        push_pad(&mut msg, 8);
        msg.extend_from_slice(&body);
        msg
    }

    #[derive(Debug, PartialEq, Eq)]
    pub(super) enum DbusParse {
        NeedMore,
        Malformed,
        Message { consumed: usize, wake: bool },
    }

    fn read_u32_endian(bytes: &[u8], little: bool) -> u32 {
        let arr = [bytes[0], bytes[1], bytes[2], bytes[3]];
        if little {
            u32::from_le_bytes(arr)
        } else {
            u32::from_be_bytes(arr)
        }
    }

    /// Parses one complete D-Bus binary message from the front of `buf`, reporting whether it is a
    /// `org.freedesktop.login1.Manager.PrepareForSleep(false)` wake signal.
    pub(super) fn try_parse_dbus_message(buf: &[u8]) -> DbusParse {
        if buf.len() < 16 {
            return DbusParse::NeedMore;
        }
        let little = match buf[0] {
            b'l' => true,
            b'B' => false,
            _ => return DbusParse::Malformed,
        };
        let msg_type = buf[1];
        let body_len = read_u32_endian(&buf[4..8], little) as usize;
        let fields_len = read_u32_endian(&buf[12..16], little) as usize;
        let header_end = align_up(16usize.saturating_add(fields_len), 8);
        let total = header_end.saturating_add(body_len);
        if total > MAX_DBUS_MSG_BYTES || header_end < 16 {
            return DbusParse::Malformed;
        }
        if buf.len() < total {
            return DbusParse::NeedMore;
        }

        let mut wake = false;
        if msg_type == 4 && body_len >= 4 {
            // SIGNAL: inspect header fields for interface + member.
            let fields = &buf[16..16 + fields_len];
            let (iface, member) = parse_signal_iface_and_member(fields, little);
            if iface.as_deref() == Some("org.freedesktop.login1.Manager")
                && member.as_deref() == Some("PrepareForSleep")
            {
                let sleeping = read_u32_endian(&buf[header_end..header_end + 4], little) != 0;
                if !sleeping {
                    wake = true;
                }
            }
        }
        DbusParse::Message {
            consumed: total,
            wake,
        }
    }

    fn parse_signal_iface_and_member(
        fields: &[u8],
        little: bool,
    ) -> (Option<String>, Option<String>) {
        let mut iface = None;
        let mut member = None;
        let mut pos = 0usize;
        while pos < fields.len() {
            pos = align_up(pos, 8);
            if pos + 3 > fields.len() {
                break;
            }
            let code = fields[pos];
            let sig_len = fields[pos + 1] as usize;
            let sig_start = pos + 2;
            let sig_end = sig_start + sig_len;
            if sig_end >= fields.len() {
                break;
            }
            let sig = &fields[sig_start..sig_end];
            pos = sig_end + 1; // skip trailing NUL of signature
            match sig {
                b"s" | b"o" => {
                    pos = align_up(pos, 4);
                    if pos + 4 > fields.len() {
                        break;
                    }
                    let slen = read_u32_endian(&fields[pos..pos + 4], little) as usize;
                    pos += 4;
                    if pos + slen >= fields.len() {
                        break;
                    }
                    let val = String::from_utf8_lossy(&fields[pos..pos + slen]).into_owned();
                    pos += slen + 1;
                    match code {
                        2 => iface = Some(val),
                        3 => member = Some(val),
                        _ => {}
                    }
                }
                b"g" => {
                    if pos >= fields.len() {
                        break;
                    }
                    let glen = fields[pos] as usize;
                    pos += 1 + glen + 1;
                }
                b"u" | b"i" | b"b" | b"h" => {
                    pos = align_up(pos, 4) + 4;
                }
                b"y" => {
                    pos += 1;
                }
                b"n" | b"q" => {
                    pos = align_up(pos, 2) + 2;
                }
                b"x" | b"t" | b"d" => {
                    pos = align_up(pos, 8) + 8;
                }
                _ => break,
            }
        }
        (iface, member)
    }
}

// ── macOS: IOKit IORegisterForSystemPower + Network.framework NWPathMonitor ───────────────────

#[cfg(target_os = "macos")]
mod macos {
    use std::ffi::{c_char, c_void};
    use std::ptr;
    use std::sync::atomic::{AtomicU32, Ordering};
    use std::sync::{mpsc as std_mpsc, Arc, Mutex};
    use std::thread::{self, JoinHandle};

    use block2::{Block, RcBlock};

    use super::OsEventReason;

    type CFAllocatorRef = *const c_void;
    type CFIndex = isize;
    type CFRunLoopRef = *mut c_void;
    type CFRunLoopSourceRef = *mut c_void;
    type CFStringRef = *const c_void;
    type IoConnect = u32;
    type IoObject = u32;
    type IoService = u32;
    type IONotificationPortRef = *mut c_void;

    type IOServiceInterestCallback = unsafe extern "C" fn(
        refcon: *mut c_void,
        service: IoService,
        message_type: u32,
        message_argument: *mut c_void,
    );

    const K_IO_MESSAGE_CAN_SYSTEM_SLEEP: u32 = 0xe000_0270;
    const K_IO_MESSAGE_SYSTEM_WILL_SLEEP: u32 = 0xe000_0280;
    const K_IO_MESSAGE_SYSTEM_HAS_POWERED_ON: u32 = 0xe000_0300;

    #[repr(C)]
    struct CFRunLoopSourceContext {
        version: CFIndex,
        info: *mut c_void,
        retain: Option<unsafe extern "C" fn(*const c_void) -> *const c_void>,
        release: Option<unsafe extern "C" fn(*const c_void)>,
        copy_description: Option<unsafe extern "C" fn(*const c_void) -> CFStringRef>,
        equal: Option<unsafe extern "C" fn(*const c_void, *const c_void) -> u8>,
        hash: Option<unsafe extern "C" fn(*const c_void) -> usize>,
        schedule: Option<unsafe extern "C" fn(*mut c_void, CFRunLoopRef, CFStringRef)>,
        cancel: Option<unsafe extern "C" fn(*mut c_void, CFRunLoopRef, CFStringRef)>,
        perform: Option<unsafe extern "C" fn(*mut c_void)>,
    }

    #[link(name = "CoreFoundation", kind = "framework")]
    extern "C" {
        static kCFRunLoopCommonModes: CFStringRef;
        fn CFRunLoopGetCurrent() -> CFRunLoopRef;
        fn CFRunLoopRun();
        fn CFRunLoopStop(rl: CFRunLoopRef);
        fn CFRunLoopWakeUp(rl: CFRunLoopRef);
        fn CFRunLoopAddSource(rl: CFRunLoopRef, source: CFRunLoopSourceRef, mode: CFStringRef);
        fn CFRunLoopRemoveSource(rl: CFRunLoopRef, source: CFRunLoopSourceRef, mode: CFStringRef);
        fn CFRunLoopSourceCreate(
            allocator: CFAllocatorRef,
            order: CFIndex,
            context: *mut CFRunLoopSourceContext,
        ) -> CFRunLoopSourceRef;
        fn CFRunLoopSourceSignal(source: CFRunLoopSourceRef);
        fn CFRunLoopSourceInvalidate(source: CFRunLoopSourceRef);
        fn CFRetain(cf: *const c_void) -> *const c_void;
        fn CFRelease(cf: *const c_void);
    }

    #[link(name = "IOKit", kind = "framework")]
    extern "C" {
        fn IORegisterForSystemPower(
            refcon: *mut c_void,
            the_port_ref: *mut IONotificationPortRef,
            callback: IOServiceInterestCallback,
            notifier: *mut IoObject,
        ) -> IoConnect;
        fn IODeregisterForSystemPower(notifier: *mut IoObject) -> i32;
        fn IOAllowPowerChange(kernel_port: IoConnect, notification_id: isize) -> i32;
        fn IOServiceClose(connect: IoConnect) -> i32;
        fn IONotificationPortGetRunLoopSource(notify: IONotificationPortRef) -> CFRunLoopSourceRef;
        fn IONotificationPortDestroy(notify: IONotificationPortRef);
    }

    type DispatchQueueRef = *mut c_void;
    type NwPathMonitorRef = *mut c_void;
    type NwPathRef = *mut c_void;

    extern "C" {
        fn dispatch_queue_create(label: *const c_char, attr: *const c_void) -> DispatchQueueRef;
        fn dispatch_release(object: *mut c_void);
    }

    #[link(name = "Network", kind = "framework")]
    extern "C" {
        fn nw_path_monitor_create() -> NwPathMonitorRef;
        fn nw_path_monitor_set_queue(monitor: NwPathMonitorRef, queue: DispatchQueueRef);
        fn nw_path_monitor_set_update_handler(
            monitor: NwPathMonitorRef,
            handler: *const Block<dyn Fn(NwPathRef)>,
        );
        fn nw_path_monitor_set_cancel_handler(
            monitor: NwPathMonitorRef,
            handler: *const Block<dyn Fn()>,
        );
        fn nw_path_monitor_start(monitor: NwPathMonitorRef);
        fn nw_path_monitor_cancel(monitor: NwPathMonitorRef);
        fn nw_path_is_equal(path: NwPathRef, other_path: NwPathRef) -> bool;
        fn nw_retain(obj: *mut c_void) -> *mut c_void;
        fn nw_release(obj: *mut c_void);
    }

    pub(super) struct MacListeners {
        power: Option<PowerListener>,
        path_monitor: Option<PathMonitor>,
    }

    impl MacListeners {
        pub(super) fn start(on_event: Arc<dyn Fn(OsEventReason) + Send + Sync>) -> Self {
            let power = start_power_listener(Arc::clone(&on_event));
            let path_monitor = start_path_monitor(on_event);
            Self {
                power,
                path_monitor,
            }
        }
    }

    impl Drop for MacListeners {
        fn drop(&mut self) {
            if let Some(p) = self.power.take() {
                p.stop();
            }
            if let Some(m) = self.path_monitor.take() {
                m.stop();
            }
        }
    }

    struct PowerContext {
        root_port: AtomicU32,
        on_event: Arc<dyn Fn(OsEventReason) + Send + Sync>,
    }

    struct RunLoopStopHandle {
        rl: CFRunLoopRef,
        stop_source: CFRunLoopSourceRef,
    }

    // SAFETY: `CFRunLoopRef` and `CFRunLoopSourceRef` are thread-safe for
    // `CFRunLoopSourceSignal` and `CFRunLoopWakeUp`, and both are retained for this handle.
    unsafe impl Send for RunLoopStopHandle {}

    impl RunLoopStopHandle {
        fn signal_stop(&self) {
            // SAFETY: both pointers are retained valid CoreFoundation objects.
            unsafe {
                CFRunLoopSourceSignal(self.stop_source);
                CFRunLoopWakeUp(self.rl);
            }
        }
    }

    impl Drop for RunLoopStopHandle {
        fn drop(&mut self) {
            // SAFETY: balances the `CFRetain` calls made before sending across threads.
            unsafe {
                CFRelease(self.stop_source.cast::<c_void>());
                CFRelease(self.rl.cast::<c_void>());
            }
        }
    }

    struct PowerListener {
        stop_handle: RunLoopStopHandle,
        thread: Option<JoinHandle<()>>,
    }

    impl PowerListener {
        fn stop(mut self) {
            self.stop_handle.signal_stop();
            if let Some(handle) = self.thread.take() {
                let _ = handle.join();
            }
        }
    }

    unsafe extern "C" fn stop_source_perform(_info: *mut c_void) {
        // SAFETY: invoked on the power listener's own CFRunLoop thread.
        unsafe {
            CFRunLoopStop(CFRunLoopGetCurrent());
        }
    }

    unsafe extern "C" fn power_callback(
        refcon: *mut c_void,
        _service: IoService,
        message_type: u32,
        message_argument: *mut c_void,
    ) {
        if refcon.is_null() {
            return;
        }
        // SAFETY: `refcon` points to the live `PowerContext` boxed for the thread's lifetime.
        let ctx = unsafe { &*(refcon as *const PowerContext) };
        match message_type {
            K_IO_MESSAGE_CAN_SYSTEM_SLEEP | K_IO_MESSAGE_SYSTEM_WILL_SLEEP => {
                let port = ctx.root_port.load(Ordering::Acquire);
                if port != 0 {
                    // Must acknowledge immediately or macOS stalls sleep for 30 s.
                    // SAFETY: `port` is the active `IORegisterForSystemPower` root port.
                    unsafe {
                        let _ = IOAllowPowerChange(port, message_argument as isize);
                    }
                }
            }
            K_IO_MESSAGE_SYSTEM_HAS_POWERED_ON => {
                (ctx.on_event)(OsEventReason::Wake);
            }
            _ => {}
        }
    }

    fn start_power_listener(
        on_event: Arc<dyn Fn(OsEventReason) + Send + Sync>,
    ) -> Option<PowerListener> {
        let (ready_tx, ready_rx) = std_mpsc::sync_channel::<Option<RunLoopStopHandle>>(1);
        let thread = match thread::Builder::new()
            .name("wall-iokit-power".into())
            .spawn(move || {
                let ctx = Box::new(PowerContext {
                    root_port: AtomicU32::new(0),
                    on_event,
                });
                let refcon = (&*ctx as *const PowerContext) as *mut c_void;

                let mut notify_port: IONotificationPortRef = ptr::null_mut();
                let mut notifier: IoObject = 0;

                // SAFETY: all pointers are valid; `ctx` outlives `IODeregisterForSystemPower`.
                let root_port = unsafe {
                    IORegisterForSystemPower(
                        refcon,
                        &mut notify_port,
                        power_callback,
                        &mut notifier,
                    )
                };
                if root_port == 0 || notify_port.is_null() {
                    log::warn!(
                        "IOKit IORegisterForSystemPower failed; continuing without wake listener"
                    );
                    let _ = ready_tx.send(None);
                    return;
                }
                ctx.root_port.store(root_port, Ordering::Release);

                // SAFETY: creating CoreFoundation run loop sources on the current thread.
                unsafe {
                    let rl = CFRunLoopGetCurrent();
                    let power_source = IONotificationPortGetRunLoopSource(notify_port);
                    let mut src_ctx = CFRunLoopSourceContext {
                        version: 0,
                        info: ptr::null_mut(),
                        retain: None,
                        release: None,
                        copy_description: None,
                        equal: None,
                        hash: None,
                        schedule: None,
                        cancel: None,
                        perform: Some(stop_source_perform),
                    };
                    let stop_source = CFRunLoopSourceCreate(ptr::null(), 0, &mut src_ctx);
                    if power_source.is_null() || stop_source.is_null() {
                        if !stop_source.is_null() {
                            CFRelease(stop_source.cast::<c_void>());
                        }
                        let _ = IODeregisterForSystemPower(&mut notifier);
                        let _ = IOServiceClose(root_port);
                        IONotificationPortDestroy(notify_port);
                        log::warn!("IOKit run loop setup failed; continuing without wake listener");
                        let _ = ready_tx.send(None);
                        return;
                    }

                    CFRunLoopAddSource(rl, power_source, kCFRunLoopCommonModes);
                    CFRunLoopAddSource(rl, stop_source, kCFRunLoopCommonModes);

                    CFRetain(rl.cast::<c_void>());
                    CFRetain(stop_source.cast::<c_void>());
                    let _ = ready_tx.send(Some(RunLoopStopHandle { rl, stop_source }));

                    log::debug!("listening for macOS IOKit system wake events");
                    CFRunLoopRun();

                    CFRunLoopSourceInvalidate(stop_source);
                    CFRunLoopRemoveSource(rl, stop_source, kCFRunLoopCommonModes);
                    CFRunLoopRemoveSource(rl, power_source, kCFRunLoopCommonModes);
                    CFRelease(stop_source.cast::<c_void>());

                    let _ = IODeregisterForSystemPower(&mut notifier);
                    let _ = IOServiceClose(root_port);
                    IONotificationPortDestroy(notify_port);
                }
                drop(ctx);
            }) {
            Ok(h) => h,
            Err(e) => {
                log::warn!("spawning IOKit power listener failed ({e}); continuing without it");
                return None;
            }
        };

        match ready_rx.recv().ok().flatten() {
            Some(stop_handle) => Some(PowerListener {
                stop_handle,
                thread: Some(thread),
            }),
            None => {
                let _ = thread.join();
                None
            }
        }
    }

    struct RetainedNwPath(NwPathRef);

    // SAFETY: `nw_path_t` is an immutable reference-counted Network.framework object.
    unsafe impl Send for RetainedNwPath {}

    impl Drop for RetainedNwPath {
        fn drop(&mut self) {
            if !self.0.is_null() {
                // SAFETY: balances `nw_retain`.
                unsafe { nw_release(self.0) };
            }
        }
    }

    struct PathMonitor {
        monitor: NwPathMonitorRef,
        queue: DispatchQueueRef,
        cancel_rx: std_mpsc::Receiver<()>,
        _update_block: RcBlock<dyn Fn(NwPathRef)>,
        _cancel_block: RcBlock<dyn Fn()>,
    }

    // SAFETY: `nw_path_monitor_t` and `dispatch_queue_t` are thread-safe Apple objects.
    unsafe impl Send for PathMonitor {}

    impl PathMonitor {
        fn stop(self) {
            // SAFETY: `monitor` is a valid started `nw_path_monitor_t`.
            unsafe { nw_path_monitor_cancel(self.monitor) };
            let _ = self.cancel_rx.recv();
            // SAFETY: balances `nw_path_monitor_create` and `dispatch_queue_create`.
            unsafe {
                nw_release(self.monitor);
                dispatch_release(self.queue);
            }
        }
    }

    fn start_path_monitor(
        on_event: Arc<dyn Fn(OsEventReason) + Send + Sync>,
    ) -> Option<PathMonitor> {
        // SAFETY: static NUL-terminated label, serial queue (`attr = NULL`).
        let queue =
            unsafe { dispatch_queue_create(c"glyph3d.wall.nw-path-monitor".as_ptr(), ptr::null()) };
        if queue.is_null() {
            log::warn!("dispatch_queue_create failed; continuing without NWPathMonitor");
            return None;
        }
        // SAFETY: creates a new `nw_path_monitor_t` watching all interfaces.
        let monitor = unsafe { nw_path_monitor_create() };
        if monitor.is_null() {
            // SAFETY: balances `dispatch_queue_create`.
            unsafe { dispatch_release(queue) };
            log::warn!("nw_path_monitor_create failed; continuing without NWPathMonitor");
            return None;
        }

        let prev_path: Arc<Mutex<Option<RetainedNwPath>>> = Arc::new(Mutex::new(None));
        let update_block = RcBlock::new(move |path: NwPathRef| {
            if path.is_null() {
                return;
            }
            let Ok(mut guard) = prev_path.lock() else {
                return;
            };
            let should_probe = match guard.as_ref() {
                // Skip the initial snapshot delivered immediately on `nw_path_monitor_start`.
                None => false,
                Some(prev) => {
                    // SAFETY: both pointers are non-null valid `nw_path_t` objects.
                    !unsafe { nw_path_is_equal(prev.0, path) }
                }
            };
            // SAFETY: retains `path` until replaced or dropped.
            let retained = unsafe { nw_retain(path) };
            *guard = Some(RetainedNwPath(retained));
            drop(guard);

            if should_probe {
                on_event(OsEventReason::Network);
            }
        });

        let (cancel_tx, cancel_rx) = std_mpsc::sync_channel::<()>(1);
        let cancel_tx = Mutex::new(Some(cancel_tx));
        let cancel_block = RcBlock::new(move || {
            if let Ok(mut guard) = cancel_tx.lock() {
                if let Some(tx) = guard.take() {
                    let _ = tx.send(());
                }
            }
        });

        // SAFETY: `monitor`, `queue`, and both heap blocks are valid.
        unsafe {
            nw_path_monitor_set_queue(monitor, queue);
            nw_path_monitor_set_update_handler(
                monitor,
                RcBlock::as_ptr(&update_block).cast_const(),
            );
            nw_path_monitor_set_cancel_handler(
                monitor,
                RcBlock::as_ptr(&cancel_block).cast_const(),
            );
            nw_path_monitor_start(monitor);
        }

        log::debug!("listening for macOS NWPathMonitor network path changes");

        Some(PathMonitor {
            monitor,
            queue,
            cancel_rx,
            _update_block: update_block,
            _cancel_block: cancel_block,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn format_local_hhmm_always_produces_valid_clock_string() {
        let s = format_local_hhmm(1_796_662_800_000);
        assert_eq!(s.len(), 5, "expected HH:MM, got {s:?}");
        assert_eq!(&s[2..3], ":");
        let hh: u32 = s[0..2].parse().unwrap();
        let mm: u32 = s[3..5].parse().unwrap();
        assert!(hh < 24 && mm < 60);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn netlink_parser_detects_addr_and_route_changes() {
        let make_hdr = |nlmsg_type: u16| {
            let mut buf = [0u8; 16];
            buf[0..4].copy_from_slice(&16u32.to_ne_bytes());
            buf[4..6].copy_from_slice(&nlmsg_type.to_ne_bytes());
            buf
        };
        assert!(linux::parse_netlink_changed(&make_hdr(libc::RTM_NEWADDR)));
        assert!(linux::parse_netlink_changed(&make_hdr(libc::RTM_DELADDR)));
        assert!(linux::parse_netlink_changed(&make_hdr(libc::RTM_NEWROUTE)));
        assert!(linux::parse_netlink_changed(&make_hdr(libc::RTM_DELROUTE)));
        assert!(!linux::parse_netlink_changed(&make_hdr(
            libc::NLMSG_NOOP as u16
        )));
        assert!(!linux::parse_netlink_changed(&[0u8; 8]));
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn logind_dbus_mock_socket_fires_wake_only_on_prepare_for_sleep_false() {
        use std::io::{Read as _, Write as _};
        use std::os::unix::net::UnixListener;
        use std::sync::mpsc;
        use std::time::Duration;

        let dir = std::env::temp_dir().join(format!("g3d-dbus-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let sock = dir.join("sys.sock");
        let listener = UnixListener::bind(&sock).unwrap();

        fn build_prepare_for_sleep_signal(serial: u32, sleeping: bool) -> Vec<u8> {
            let mut fields = Vec::new();
            let push_str = |out: &mut Vec<u8>, code: u8, sig_b: u8, v: &str| {
                while !out.len().is_multiple_of(8) {
                    out.push(0);
                }
                out.push(code);
                out.push(1);
                out.push(sig_b);
                out.push(0);
                while !out.len().is_multiple_of(4) {
                    out.push(0);
                }
                out.extend_from_slice(&(v.len() as u32).to_le_bytes());
                out.extend_from_slice(v.as_bytes());
                out.push(0);
            };
            push_str(&mut fields, 1, b'o', "/org/freedesktop/login1");
            push_str(&mut fields, 2, b's', "org.freedesktop.login1.Manager");
            push_str(&mut fields, 3, b's', "PrepareForSleep");

            let body = (u32::from(sleeping)).to_le_bytes();
            let mut msg = vec![b'l', 4, 0, 1]; // little-endian, SIGNAL, flags=0, version=1
            msg.extend_from_slice(&(body.len() as u32).to_le_bytes());
            msg.extend_from_slice(&serial.to_le_bytes());
            msg.extend_from_slice(&(fields.len() as u32).to_le_bytes());
            msg.extend_from_slice(&fields);
            while !msg.len().is_multiple_of(8) {
                msg.push(0);
            }
            msg.extend_from_slice(&body);
            msg
        }

        let server = std::thread::spawn(move || {
            let (mut s, _) = listener.accept().unwrap();
            let mut buf = [0u8; 256];
            let n = s.read(&mut buf).unwrap();
            assert!(
                buf[..n].starts_with(b"\0AUTH EXTERNAL "),
                "expected D-Bus EXTERNAL auth"
            );
            s.write_all(b"OK 0123456789abcdef\r\n").unwrap();
            // Read BEGIN + Hello + AddMatch.
            let mut seen = Vec::new();
            while !seen.windows(7).any(|w| w == b"BEGIN\r\n") {
                let m = s.read(&mut buf).unwrap();
                assert!(m > 0);
                seen.extend_from_slice(&buf[..m]);
            }
            // Send PrepareForSleep(true) (going to sleep — must NOT wake) followed by
            // PrepareForSleep(false) (resumed from sleep — MUST fire Wake).
            s.write_all(&build_prepare_for_sleep_signal(10, true))
                .unwrap();
            s.write_all(&build_prepare_for_sleep_signal(11, false))
                .unwrap();
            // Keep open until client drops.
            let mut sink = [0u8; 64];
            while s.read(&mut sink).unwrap_or(0) > 0 {}
        });

        let (ev_tx, ev_rx) = mpsc::channel();
        let (stop_wr, handle) = linux::start_logind_listener(
            &sock,
            Arc::new(move |reason| {
                let _ = ev_tx.send(reason);
            }),
        );
        assert!(stop_wr.is_some() && handle.is_some());

        assert_eq!(
            ev_rx.recv_timeout(Duration::from_secs(5)).unwrap(),
            OsEventReason::Wake
        );
        // Only the `false` signal fired; no second spurious event.
        assert!(ev_rx.try_recv().is_err());

        drop(stop_wr);
        handle.unwrap().join().unwrap();
        server.join().unwrap();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn real_linux_listeners_start_and_stop_cleanly() {
        // Verifies AF_NETLINK NETLINK_ROUTE and (when present) /run/dbus/system_bus_socket
        // handshake cleanly and tear down immediately on Drop without blocking.
        let listeners = OsEventListeners::start(Arc::new(|_| {}));
        drop(listeners);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn real_system_dbus_accepts_hello_and_add_match() {
        use std::io::Read as _;
        use std::path::Path;

        let sock = Path::new("/run/dbus/system_bus_socket");
        if !sock.exists() {
            return;
        }
        let mut stream = linux::dbus_connect_and_subscribe(sock).unwrap();
        stream.set_nonblocking(false).unwrap();
        stream
            .set_read_timeout(Some(std::time::Duration::from_secs(5)))
            .unwrap();

        let mut buf = Vec::new();
        let mut chunk = [0u8; 4096];
        let mut method_returns = 0usize;
        while method_returns < 2 {
            let n = stream.read(&mut chunk).unwrap();
            assert!(
                n > 0,
                "system D-Bus closed before answering Hello + AddMatch"
            );
            buf.extend_from_slice(&chunk[..n]);
            loop {
                let msg_type = buf.get(1).copied();
                match linux::try_parse_dbus_message(&buf) {
                    linux::DbusParse::NeedMore => break,
                    linux::DbusParse::Malformed => panic!("malformed frame from system D-Bus"),
                    linux::DbusParse::Message { consumed, wake } => {
                        assert!(!wake);
                        buf.drain(..consumed);
                        if msg_type == Some(2) {
                            // METHOD_RETURN
                            method_returns += 1;
                        } else if msg_type == Some(3) {
                            panic!("system D-Bus returned ERROR to Hello or AddMatch");
                        }
                    }
                }
            }
        }
        assert_eq!(method_returns, 2);
    }
}
