//! OS wake and network-change listeners for the wall (zero timers, zero polling).
//!
//! - **Linux:** `AF_NETLINK` `NETLINK_ROUTE` (seeded with `RTM_GETADDR`/`RTM_GETROUTE`; tracks a
//!   `(family, ifindex, addr)` set ignoring link/host-local and IPv6 temporary/tentative churn,
//!   plus main-table unicast default routes) and `systemd-logind` `PrepareForSleep(false)` directly
//!   over `/run/dbus/system_bus_socket` (zero external crates, zero Tokio, zero subprocesses).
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
    use std::collections::{HashMap, HashSet};
    use std::io::{self, Read as _, Write as _};
    use std::os::fd::{AsRawFd as _, FromRawFd as _, OwnedFd};
    use std::os::unix::net::UnixStream;
    use std::path::Path;
    use std::sync::Arc;
    use std::thread::{self, JoinHandle};

    use super::OsEventReason;

    const NETLINK_BUF_SIZE: usize = 32 * 1024;
    const NLMSG_HDR_LEN: usize = 16;
    const IFADDRMSG_LEN: usize = 8;
    const RTMSG_LEN: usize = 12;
    const RTA_HDR_LEN: usize = 4;

    // Linux kernel rtnetlink ABI constants (<linux/if_addr.h>, <linux/rtnetlink.h>).
    const IFA_ADDRESS: u16 = 1;
    const IFA_LOCAL: u16 = 2;
    const IFA_FLAGS: u16 = 8;
    const IFA_F_TEMPORARY: u32 = 0x01; // RFC 4941 IPv6 privacy temporary address
    const IFA_F_TENTATIVE: u32 = 0x40; // IPv6 DAD in progress

    const RTA_OIF: u16 = 4;
    const RTA_GATEWAY: u16 = 5;
    const RTA_PRIORITY: u16 = 6;
    const RTA_MULTIPATH: u16 = 9;
    const RTA_TABLE: u16 = 15;
    const RTM_F_CLONED: u32 = 0x200;
    const NLA_TYPE_MASK: u16 = 0x3fff;

    const DBUS_SERIAL_HELLO: u32 = 1;
    const DBUS_SERIAL_ADD_MATCH: u32 = 2;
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

    pub(super) fn make_stop_pipe() -> io::Result<(OwnedFd, OwnedFd)> {
        let mut fds = [0 as libc::c_int; 2];
        // SAFETY: `pipe2` initializes both descriptors on success.
        if unsafe { libc::pipe2(fds.as_mut_ptr(), libc::O_CLOEXEC | libc::O_NONBLOCK) } < 0 {
            return Err(io::Error::last_os_error());
        }
        // SAFETY: both descriptors are newly created and owned.
        Ok(unsafe { (OwnedFd::from_raw_fd(fds[0]), OwnedFd::from_raw_fd(fds[1])) })
    }

    // ── Netlink route/address listener ─────────────────────────────────────────

    pub(super) fn open_netlink_route_socket() -> io::Result<OwnedFd> {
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

    #[derive(Clone, Debug, PartialEq, Eq, Hash)]
    struct AddrKey {
        family: u8,
        ifindex: u32,
        addr: [u8; 16],
        addr_len: u8,
    }

    #[derive(Clone, Debug, PartialEq, Eq, Hash)]
    struct RouteSlot {
        family: u8,
        priority: u32,
        oif: u32,
    }

    /// Tracks the current set of routable `(family, ifindex, addr)` interface addresses and
    /// main-table unicast default routes so periodic IPv6 RA lifetime refreshes, RFC 4941
    /// temporary-address rotations, and docker/veth link-local or local-table churn never trigger
    /// spurious network probes.
    #[derive(Default, Debug)]
    pub(super) struct NetlinkState {
        seeded_addrs: bool,
        seeded_routes: bool,
        addrs: HashSet<AddrKey>,
        routes: HashMap<RouteSlot, Vec<u8>>,
    }

    impl NetlinkState {
        #[cfg(test)]
        pub(super) fn mark_seeded(&mut self) {
            self.seeded_addrs = true;
            self.seeded_routes = true;
        }

        #[cfg(test)]
        pub(super) fn is_seeded(&self) -> bool {
            self.seeded_addrs && self.seeded_routes
        }

        /// Processes every netlink message in `data`, updating the tracked address/route state
        /// and returning `true` iff the tracked network state actually changed.
        pub(super) fn process_packet(&mut self, data: &[u8]) -> bool {
            let mut changed = false;
            let mut offset = 0usize;
            while offset + NLMSG_HDR_LEN <= data.len() {
                let hdr = &data[offset..offset + NLMSG_HDR_LEN];
                let nlmsg_len = u32::from_ne_bytes([hdr[0], hdr[1], hdr[2], hdr[3]]) as usize;
                let nlmsg_type = u16::from_ne_bytes([hdr[4], hdr[5]]);
                if nlmsg_len < NLMSG_HDR_LEN || offset.saturating_add(nlmsg_len) > data.len() {
                    break;
                }
                let payload = &data[offset + NLMSG_HDR_LEN..offset + nlmsg_len];
                let msg_changed = match nlmsg_type {
                    libc::RTM_NEWADDR => self.handle_addr(payload, true),
                    libc::RTM_DELADDR => self.handle_addr(payload, false),
                    libc::RTM_NEWROUTE => self.handle_route(payload, true),
                    libc::RTM_DELROUTE => self.handle_route(payload, false),
                    _ => false,
                };
                if msg_changed {
                    changed = true;
                }
                let step = (nlmsg_len + 3) & !3;
                if step == 0 {
                    break;
                }
                offset = offset.saturating_add(step);
            }
            changed
        }

        fn handle_addr(&mut self, payload: &[u8], is_new: bool) -> bool {
            if payload.len() < IFADDRMSG_LEN {
                return false;
            }
            let family = payload[0];
            let expected_len = match i32::from(family) {
                libc::AF_INET => 4usize,
                libc::AF_INET6 => 16usize,
                _ => return false,
            };
            let mut flags = u32::from(payload[2]);
            let scope = payload[3];
            // Ignore link-local (`fe80::`, `169.254.0.0/16`) and host-local (`127.0.0.1`, `::1`):
            // docker/veth pairs churn `fe80::` addresses without affecting remote reachability.
            if scope >= libc::RT_SCOPE_LINK {
                return false;
            }
            let ifindex = u32::from_ne_bytes([payload[4], payload[5], payload[6], payload[7]]);

            let mut local_addr: Option<&[u8]> = None;
            let mut peer_addr: Option<&[u8]> = None;
            for (rta_type, rta_data) in iter_rtattrs(&payload[IFADDRMSG_LEN..]) {
                match rta_type {
                    IFA_LOCAL => local_addr = Some(rta_data),
                    IFA_ADDRESS => peer_addr = Some(rta_data),
                    IFA_FLAGS if rta_data.len() >= 4 => {
                        flags = u32::from_ne_bytes([
                            rta_data[0],
                            rta_data[1],
                            rta_data[2],
                            rta_data[3],
                        ]);
                    }
                    _ => {}
                }
            }

            // Skip RFC 4941 IPv6 privacy temporary addresses (they rotate on a timer while the
            // network is unchanged) and IPv6 tentative addresses still in DAD.
            if i32::from(family) == libc::AF_INET6
                && (flags & (IFA_F_TEMPORARY | IFA_F_TENTATIVE)) != 0
            {
                return false;
            }

            let Some(raw_addr) = local_addr.or(peer_addr) else {
                return false;
            };
            if raw_addr.len() != expected_len {
                return false;
            }
            let mut addr = [0u8; 16];
            addr[..expected_len].copy_from_slice(raw_addr);
            let key = AddrKey {
                family,
                ifindex,
                addr,
                addr_len: expected_len as u8,
            };
            if is_new {
                self.addrs.insert(key)
            } else {
                let removed = self.addrs.remove(&key);
                removed || !self.seeded_addrs
            }
        }

        fn handle_route(&mut self, payload: &[u8], is_new: bool) -> bool {
            if payload.len() < RTMSG_LEN {
                return false;
            }
            let family = payload[0];
            if i32::from(family) != libc::AF_INET && i32::from(family) != libc::AF_INET6 {
                return false;
            }
            let dst_len = payload[1];
            // Only default routes (`dst_len == 0`) — subnet/host routes from docker bridges or
            // container veths do not change upstream connectivity.
            if dst_len != 0 {
                return false;
            }
            let mut table = u32::from(payload[4]);
            let rtm_type = payload[7];
            let rtm_flags = u32::from_ne_bytes([payload[8], payload[9], payload[10], payload[11]]);
            if rtm_type != libc::RTN_UNICAST || (rtm_flags & RTM_F_CLONED) != 0 {
                return false;
            }

            let mut oif: u32 = 0;
            let mut priority: u32 = 0;
            let mut gateway: Vec<u8> = Vec::new();
            let mut multipath: Option<&[u8]> = None;
            for (rta_type, rta_data) in iter_rtattrs(&payload[RTMSG_LEN..]) {
                match rta_type {
                    RTA_TABLE if rta_data.len() >= 4 => {
                        table = u32::from_ne_bytes([
                            rta_data[0],
                            rta_data[1],
                            rta_data[2],
                            rta_data[3],
                        ]);
                    }
                    RTA_OIF if rta_data.len() >= 4 => {
                        oif = u32::from_ne_bytes([
                            rta_data[0],
                            rta_data[1],
                            rta_data[2],
                            rta_data[3],
                        ]);
                    }
                    RTA_PRIORITY if rta_data.len() >= 4 => {
                        priority = u32::from_ne_bytes([
                            rta_data[0],
                            rta_data[1],
                            rta_data[2],
                            rta_data[3],
                        ]);
                    }
                    RTA_GATEWAY => {
                        gateway.clear();
                        gateway.extend_from_slice(rta_data);
                    }
                    RTA_MULTIPATH => multipath = Some(rta_data),
                    _ => {}
                }
            }
            if table != u32::from(libc::RT_TABLE_MAIN) {
                return false;
            }
            if gateway.is_empty() && oif == 0 {
                if let Some(mp) = multipath {
                    gateway.extend_from_slice(mp);
                }
            }
            let slot = RouteSlot {
                family,
                priority,
                oif,
            };
            if is_new {
                match self.routes.insert(slot, gateway.clone()) {
                    Some(prev) => prev != gateway,
                    None => true,
                }
            } else {
                let removed = match self.routes.get(&slot) {
                    Some(prev) if gateway.is_empty() || *prev == gateway => {
                        self.routes.remove(&slot);
                        true
                    }
                    _ => false,
                };
                removed || !self.seeded_routes
            }
        }
    }

    fn iter_rtattrs(mut bytes: &[u8]) -> impl Iterator<Item = (u16, &[u8])> {
        std::iter::from_fn(move || {
            if bytes.len() < RTA_HDR_LEN {
                return None;
            }
            let rta_len = u16::from_ne_bytes([bytes[0], bytes[1]]) as usize;
            let rta_type = u16::from_ne_bytes([bytes[2], bytes[3]]) & NLA_TYPE_MASK;
            if rta_len < RTA_HDR_LEN || rta_len > bytes.len() {
                bytes = &[];
                return None;
            }
            let val = &bytes[RTA_HDR_LEN..rta_len];
            let step = (rta_len + 3) & !3;
            bytes = if step >= bytes.len() {
                &[]
            } else {
                &bytes[step..]
            };
            Some((rta_type, val))
        })
    }

    fn poll_nl_or_stop(
        nl_fd: &OwnedFd,
        stop_rd: &OwnedFd,
        events: libc::c_short,
        timeout_ms: libc::c_int,
    ) -> io::Result<Option<bool>> {
        loop {
            let mut pfds = [
                libc::pollfd {
                    fd: nl_fd.as_raw_fd(),
                    events,
                    revents: 0,
                },
                libc::pollfd {
                    fd: stop_rd.as_raw_fd(),
                    events: libc::POLLIN,
                    revents: 0,
                },
            ];
            // SAFETY: `pfds` holds two valid open fds.
            let rc =
                unsafe { libc::poll(pfds.as_mut_ptr(), pfds.len() as libc::nfds_t, timeout_ms) };
            if rc < 0 {
                let err = io::Error::last_os_error();
                if err.raw_os_error() == Some(libc::EINTR) {
                    continue;
                }
                return Err(err);
            }
            if rc == 0 {
                return Ok(None);
            }
            if pfds[1].revents != 0 {
                return Ok(Some(false));
            }
            if pfds[0].revents != 0 {
                return Ok(Some(true));
            }
        }
    }

    /// Requests one `RTM_GETADDR` or `RTM_GETROUTE` dump and feeds every returned record into
    /// `state` without emitting probe events. Returns `Ok(true)` if the dump completed normally,
    /// `Ok(false)` if interrupted by `stop_rd` or timed out/rejected.
    fn run_netlink_dump(
        nl_fd: &OwnedFd,
        stop_rd: &OwnedFd,
        nlmsg_type: u16,
        seq: u32,
        body_len: usize,
        state: &mut NetlinkState,
        buf: &mut [u8],
    ) -> io::Result<bool> {
        let total = NLMSG_HDR_LEN + body_len;
        let mut req = vec![0u8; total];
        req[0..4].copy_from_slice(&(total as u32).to_ne_bytes());
        req[4..6].copy_from_slice(&nlmsg_type.to_ne_bytes());
        let flags = (libc::NLM_F_REQUEST | libc::NLM_F_DUMP) as u16;
        req[6..8].copy_from_slice(&flags.to_ne_bytes());
        req[8..12].copy_from_slice(&seq.to_ne_bytes());

        loop {
            // SAFETY: valid netlink socket and initialized request buffer.
            let n = unsafe {
                libc::send(
                    nl_fd.as_raw_fd(),
                    req.as_ptr().cast::<libc::c_void>(),
                    req.len(),
                    libc::MSG_DONTWAIT,
                )
            };
            if n >= 0 {
                break;
            }
            let err = io::Error::last_os_error();
            match err.raw_os_error() {
                Some(libc::EINTR) => continue,
                Some(libc::EAGAIN) => {
                    match poll_nl_or_stop(nl_fd, stop_rd, libc::POLLOUT, 2_000)? {
                        Some(true) => continue,
                        _ => return Ok(false),
                    }
                }
                _ => return Err(err),
            }
        }

        loop {
            match poll_nl_or_stop(nl_fd, stop_rd, libc::POLLIN, 2_000)? {
                Some(true) => {}
                _ => return Ok(false),
            }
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
                    let pkt = &buf[..n as usize];
                    let _ = state.process_packet(pkt);
                    if let Some(done_ok) = dump_packet_status(pkt, seq) {
                        return Ok(done_ok);
                    }
                } else if n == 0 {
                    return Ok(false);
                } else {
                    let err = io::Error::last_os_error();
                    match err.raw_os_error() {
                        Some(libc::EINTR) => continue,
                        Some(libc::EAGAIN) => break,
                        _ => return Err(err),
                    }
                }
            }
        }
    }

    fn dump_packet_status(data: &[u8], expected_seq: u32) -> Option<bool> {
        let mut offset = 0usize;
        while offset + NLMSG_HDR_LEN <= data.len() {
            let hdr = &data[offset..offset + NLMSG_HDR_LEN];
            let nlmsg_len = u32::from_ne_bytes([hdr[0], hdr[1], hdr[2], hdr[3]]) as usize;
            let nlmsg_type = u16::from_ne_bytes([hdr[4], hdr[5]]);
            let nlmsg_seq = u32::from_ne_bytes([hdr[8], hdr[9], hdr[10], hdr[11]]);
            if nlmsg_len < NLMSG_HDR_LEN || offset.saturating_add(nlmsg_len) > data.len() {
                break;
            }
            if nlmsg_seq == expected_seq {
                if nlmsg_type == libc::NLMSG_DONE as u16 {
                    return Some(true);
                }
                if nlmsg_type == libc::NLMSG_ERROR as u16 {
                    let payload = &data[offset + NLMSG_HDR_LEN..offset + nlmsg_len];
                    if payload.len() >= 4 {
                        let code =
                            i32::from_ne_bytes([payload[0], payload[1], payload[2], payload[3]]);
                        if code != 0 {
                            return Some(false);
                        }
                    }
                }
            }
            let step = (nlmsg_len + 3) & !3;
            if step == 0 {
                break;
            }
            offset = offset.saturating_add(step);
        }
        None
    }

    pub(super) fn seed_netlink_state(
        nl_fd: &OwnedFd,
        stop_rd: &OwnedFd,
        seq_counter: &mut u32,
        buf: &mut [u8],
    ) -> NetlinkState {
        let mut state = NetlinkState::default();
        *seq_counter = seq_counter.wrapping_add(1).max(1);
        match run_netlink_dump(
            nl_fd,
            stop_rd,
            libc::RTM_GETADDR,
            *seq_counter,
            IFADDRMSG_LEN,
            &mut state,
            buf,
        ) {
            Ok(true) => state.seeded_addrs = true,
            Ok(false) => {}
            Err(e) => log::debug!("wall netlink initial RTM_GETADDR seed failed ({e})"),
        }
        *seq_counter = seq_counter.wrapping_add(1).max(1);
        match run_netlink_dump(
            nl_fd,
            stop_rd,
            libc::RTM_GETROUTE,
            *seq_counter,
            RTMSG_LEN,
            &mut state,
            buf,
        ) {
            Ok(true) => state.seeded_routes = true,
            Ok(false) => {}
            Err(e) => log::debug!("wall netlink initial RTM_GETROUTE seed failed ({e})"),
        }
        state
    }

    fn run_netlink_loop(
        nl_fd: OwnedFd,
        stop_rd: OwnedFd,
        on_event: Arc<dyn Fn(OsEventReason) + Send + Sync>,
    ) {
        let mut buf = vec![0u8; NETLINK_BUF_SIZE];
        let mut seq_counter = 0u32;
        let mut state = seed_netlink_state(&nl_fd, &stop_rd, &mut seq_counter, &mut buf);
        loop {
            match poll_nl_or_stop(&nl_fd, &stop_rd, libc::POLLIN, -1) {
                Ok(Some(true)) => {}
                Ok(Some(false)) | Ok(None) => break,
                Err(e) => {
                    log::warn!("wall netlink poll failed ({e}); stopping netlink listener");
                    break;
                }
            }

            // Drain every immediately queued datagram so a burst produces one coalesced probe.
            let mut changed = false;
            let mut overflowed = false;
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
                    if state.process_packet(&buf[..n as usize]) {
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
                            overflowed = true;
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
            if overflowed && !fatal {
                state = seed_netlink_state(&nl_fd, &stop_rd, &mut seq_counter, &mut buf);
            }
            if changed {
                on_event(OsEventReason::Network);
            }
            if fatal {
                break;
            }
        }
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
            DBUS_SERIAL_HELLO,
            "/org/freedesktop/DBus",
            "org.freedesktop.DBus",
            "org.freedesktop.DBus",
            "Hello",
            None,
        );
        write_all_cancellable(&mut stream, &hello, stop_rd)?;

        // 2. org.freedesktop.DBus.AddMatch for PrepareForSleep.
        let add_match = encode_dbus_method_call(
            DBUS_SERIAL_ADD_MATCH,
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
        let mut warned_setup_error = false;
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
                    DbusParse::Error {
                        consumed,
                        reply_serial,
                        error_name,
                    } => {
                        buf.drain(..consumed);
                        if !warned_setup_error
                            && matches!(
                                reply_serial,
                                Some(DBUS_SERIAL_HELLO | DBUS_SERIAL_ADD_MATCH) | None
                            )
                        {
                            warned_setup_error = true;
                            let op = match reply_serial {
                                Some(DBUS_SERIAL_HELLO) => "Hello",
                                Some(DBUS_SERIAL_ADD_MATCH) => "AddMatch",
                                _ => "request",
                            };
                            log::warn!(
                                "wall logind D-Bus {op} returned ERROR ({})",
                                error_name.as_deref().unwrap_or("unknown"),
                            );
                        }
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
        Error {
            consumed: usize,
            reply_serial: Option<u32>,
            error_name: Option<String>,
        },
        Message {
            consumed: usize,
            wake: bool,
        },
    }

    #[derive(Default)]
    struct DbusHeaderFields {
        path: Option<String>,
        iface: Option<String>,
        member: Option<String>,
        error_name: Option<String>,
        reply_serial: Option<u32>,
        sender: Option<String>,
    }

    fn read_u32_endian(bytes: &[u8], little: bool) -> u32 {
        let arr = [bytes[0], bytes[1], bytes[2], bytes[3]];
        if little {
            u32::from_le_bytes(arr)
        } else {
            u32::from_be_bytes(arr)
        }
    }

    fn is_valid_logind_sender(sender: Option<&str>) -> bool {
        // Real system D-Bus always populates field 7 (`SENDER`) with the bus-assigned unique
        // connection name (`:1.N`) of the sender matched by `sender='org.freedesktop.login1'`.
        match sender {
            Some("org.freedesktop.login1") => true,
            Some(s) => s.starts_with(':') && s.len() > 1,
            None => false,
        }
    }

    /// Parses one complete D-Bus binary message from the front of `buf`, reporting type-3 `ERROR`
    /// replies and `org.freedesktop.login1.Manager.PrepareForSleep(false)` wake signals.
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

        if msg_type == 3 {
            // ERROR reply.
            let fields = parse_dbus_header_fields(&buf[16..16 + fields_len], little);
            return DbusParse::Error {
                consumed: total,
                reply_serial: fields.reply_serial,
                error_name: fields.error_name,
            };
        }

        let mut wake = false;
        if msg_type == 4 && body_len >= 4 {
            // SIGNAL: verify path, interface, member, and bus sender.
            let fields = parse_dbus_header_fields(&buf[16..16 + fields_len], little);
            if fields.path.as_deref() == Some("/org/freedesktop/login1")
                && fields.iface.as_deref() == Some("org.freedesktop.login1.Manager")
                && fields.member.as_deref() == Some("PrepareForSleep")
                && is_valid_logind_sender(fields.sender.as_deref())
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

    fn parse_dbus_header_fields(fields: &[u8], little: bool) -> DbusHeaderFields {
        let mut out = DbusHeaderFields::default();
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
                        1 => out.path = Some(val),
                        2 => out.iface = Some(val),
                        3 => out.member = Some(val),
                        4 => out.error_name = Some(val),
                        7 => out.sender = Some(val),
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
                b"u" => {
                    pos = align_up(pos, 4);
                    if pos + 4 > fields.len() {
                        break;
                    }
                    let val = read_u32_endian(&fields[pos..pos + 4], little);
                    pos += 4;
                    if code == 5 {
                        out.reply_serial = Some(val);
                    }
                }
                b"i" | b"b" | b"h" => {
                    pos = align_up(pos, 4);
                    if pos + 4 > fields.len() {
                        break;
                    }
                    pos += 4;
                }
                b"y" => {
                    pos += 1;
                }
                b"n" | b"q" => {
                    pos = align_up(pos, 2);
                    if pos + 2 > fields.len() {
                        break;
                    }
                    pos += 2;
                }
                b"x" | b"t" | b"d" => {
                    pos = align_up(pos, 8);
                    if pos + 8 > fields.len() {
                        break;
                    }
                    pos += 8;
                }
                _ => break,
            }
        }
        out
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
            if self
                .cancel_rx
                .recv_timeout(std::time::Duration::from_secs(2))
                .is_err()
            {
                log::warn!("NWPathMonitor cancel callback did not arrive within 2s");
            }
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
    fn build_nlmsg(nlmsg_type: u16, payload: &[u8]) -> Vec<u8> {
        let total = 16 + payload.len();
        let aligned = (total + 3) & !3;
        let mut out = vec![0u8; aligned];
        out[0..4].copy_from_slice(&(total as u32).to_ne_bytes());
        out[4..6].copy_from_slice(&nlmsg_type.to_ne_bytes());
        out[16..16 + payload.len()].copy_from_slice(payload);
        out
    }

    #[cfg(target_os = "linux")]
    fn push_rtattr(buf: &mut Vec<u8>, rta_type: u16, data: &[u8]) {
        let len = (4 + data.len()) as u16;
        buf.extend_from_slice(&len.to_ne_bytes());
        buf.extend_from_slice(&rta_type.to_ne_bytes());
        buf.extend_from_slice(data);
        while !buf.len().is_multiple_of(4) {
            buf.push(0);
        }
    }

    #[cfg(target_os = "linux")]
    fn build_addr_msg(
        nlmsg_type: u16,
        family: u8,
        flags_u8: u8,
        ext_flags: Option<u32>,
        scope: u8,
        ifindex: u32,
        addr: &[u8],
    ) -> Vec<u8> {
        let mut payload = Vec::new();
        payload.push(family);
        payload.push(if family == libc::AF_INET as u8 {
            24
        } else {
            64
        });
        payload.push(flags_u8);
        payload.push(scope);
        payload.extend_from_slice(&ifindex.to_ne_bytes());
        push_rtattr(&mut payload, 2 /* IFA_LOCAL */, addr);
        if let Some(f) = ext_flags {
            push_rtattr(&mut payload, 8 /* IFA_FLAGS */, &f.to_ne_bytes());
        }
        build_nlmsg(nlmsg_type, &payload)
    }

    #[cfg(target_os = "linux")]
    struct TestRoute<'a> {
        nlmsg_type: u16,
        family: u8,
        dst_len: u8,
        table_u8: u8,
        ext_table: Option<u32>,
        rtm_type: u8,
        rtm_flags: u32,
        oif: u32,
        priority: u32,
        gateway: &'a [u8],
    }

    #[cfg(target_os = "linux")]
    fn build_route_msg(r: TestRoute<'_>) -> Vec<u8> {
        let mut payload = vec![r.family, r.dst_len, 0, 0, r.table_u8, 0, 0, r.rtm_type];
        payload.extend_from_slice(&r.rtm_flags.to_ne_bytes());
        if let Some(t) = r.ext_table {
            push_rtattr(&mut payload, 15 /* RTA_TABLE */, &t.to_ne_bytes());
        }
        if r.oif != 0 {
            push_rtattr(&mut payload, 4 /* RTA_OIF */, &r.oif.to_ne_bytes());
        }
        if r.priority != 0 {
            push_rtattr(
                &mut payload,
                6, /* RTA_PRIORITY */
                &r.priority.to_ne_bytes(),
            );
        }
        if !r.gateway.is_empty() {
            push_rtattr(&mut payload, 5 /* RTA_GATEWAY */, r.gateway);
        }
        build_nlmsg(r.nlmsg_type, &payload)
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn netlink_state_filters_ra_refresh_temp_ipv6_link_local_and_non_default_routes() {
        let mut state = linux::NetlinkState::default();
        state.mark_seeded();

        let ipv4 = [192, 168, 1, 10];
        let ipv6_stable = [0x20, 0x01, 0x0d, 0xb8, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 1];
        let ipv6_temp = [
            0x20, 0x01, 0x0d, 0xb8, 0, 0, 0, 0, 0xab, 0xcd, 0xef, 0x01, 0, 0, 0, 2,
        ];
        let ipv6_ll = [0xfe, 0x80, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 1];

        // 1. Adding a global IPv4 fires once; re-announcing the same (family, ifindex, addr)
        //    does NOT fire; deleting it fires once; deleting again does NOT fire.
        let new_v4 = build_addr_msg(
            libc::RTM_NEWADDR,
            libc::AF_INET as u8,
            0,
            None,
            libc::RT_SCOPE_UNIVERSE,
            2,
            &ipv4,
        );
        let del_v4 = build_addr_msg(
            libc::RTM_DELADDR,
            libc::AF_INET as u8,
            0,
            None,
            libc::RT_SCOPE_UNIVERSE,
            2,
            &ipv4,
        );
        assert!(state.process_packet(&new_v4));
        assert!(
            !state.process_packet(&new_v4),
            "duplicate IPv4 NEWADDR must not fire"
        );
        assert!(state.process_packet(&del_v4));
        assert!(
            !state.process_packet(&del_v4),
            "duplicate IPv4 DELADDR must not fire"
        );

        // 2. IPv6 stable address: fires once, then repeated RA lifetime refreshes are silent.
        let new_v6 = build_addr_msg(
            libc::RTM_NEWADDR,
            libc::AF_INET6 as u8,
            0,
            None,
            libc::RT_SCOPE_UNIVERSE,
            2,
            &ipv6_stable,
        );
        assert!(state.process_packet(&new_v6));
        assert!(
            !state.process_packet(&new_v6),
            "IPv6 RA lifetime refresh for existing addr must not fire"
        );

        // 3. IPv6 RFC 4941 temporary address rotation and tentative DAD churn are silent.
        let temp_add = build_addr_msg(
            libc::RTM_NEWADDR,
            libc::AF_INET6 as u8,
            0x01,
            Some(0x01),
            libc::RT_SCOPE_UNIVERSE,
            2,
            &ipv6_temp,
        );
        let temp_del = build_addr_msg(
            libc::RTM_DELADDR,
            libc::AF_INET6 as u8,
            0x01,
            Some(0x01),
            libc::RT_SCOPE_UNIVERSE,
            2,
            &ipv6_temp,
        );
        let tentative = build_addr_msg(
            libc::RTM_NEWADDR,
            libc::AF_INET6 as u8,
            0x40,
            Some(0x40),
            libc::RT_SCOPE_UNIVERSE,
            2,
            &ipv6_temp,
        );
        assert!(!state.process_packet(&temp_add));
        assert!(!state.process_packet(&temp_del));
        assert!(!state.process_packet(&tentative));

        // 4. Link-local (docker/veth fe80::) and loopback (RT_SCOPE_HOST) are silent.
        let veth_ll = build_addr_msg(
            libc::RTM_NEWADDR,
            libc::AF_INET6 as u8,
            0,
            None,
            libc::RT_SCOPE_LINK,
            99,
            &ipv6_ll,
        );
        let loopback = build_addr_msg(
            libc::RTM_NEWADDR,
            libc::AF_INET as u8,
            0,
            None,
            libc::RT_SCOPE_HOST,
            1,
            &[127, 0, 0, 1],
        );
        assert!(!state.process_packet(&veth_ll));
        assert!(!state.process_packet(&loopback));

        // 5. Routes: local table, custom table, docker non-default subnet, cloned cache routes
        //    are ALL silent.
        let local_tbl = build_route_msg(TestRoute {
            nlmsg_type: libc::RTM_NEWROUTE,
            family: libc::AF_INET as u8,
            dst_len: 0,
            table_u8: libc::RT_TABLE_LOCAL,
            ext_table: None,
            rtm_type: libc::RTN_LOCAL,
            rtm_flags: 0,
            oif: 99,
            priority: 0,
            gateway: &[],
        });
        let custom_tbl = build_route_msg(TestRoute {
            nlmsg_type: libc::RTM_NEWROUTE,
            family: libc::AF_INET as u8,
            dst_len: 0,
            table_u8: libc::RT_TABLE_COMPAT,
            ext_table: Some(52),
            rtm_type: libc::RTN_UNICAST,
            rtm_flags: 0,
            oif: 5,
            priority: 0,
            gateway: &[10, 0, 0, 1],
        });
        let docker_subnet = build_route_msg(TestRoute {
            nlmsg_type: libc::RTM_NEWROUTE,
            family: libc::AF_INET as u8,
            dst_len: 16,
            table_u8: libc::RT_TABLE_MAIN,
            ext_table: None,
            rtm_type: libc::RTN_UNICAST,
            rtm_flags: 0,
            oif: 99,
            priority: 0,
            gateway: &[],
        });
        let cloned_cache = build_route_msg(TestRoute {
            nlmsg_type: libc::RTM_NEWROUTE,
            family: libc::AF_INET6 as u8,
            dst_len: 0,
            table_u8: libc::RT_TABLE_MAIN,
            ext_table: None,
            rtm_type: libc::RTN_UNICAST,
            rtm_flags: 0x200,
            oif: 2,
            priority: 100,
            gateway: &ipv6_ll,
        });
        assert!(!state.process_packet(&local_tbl));
        assert!(!state.process_packet(&custom_tbl));
        assert!(!state.process_packet(&docker_subnet));
        assert!(!state.process_packet(&cloned_cache));

        // 6. Main-table unicast default route fires on add, stays quiet on RA/DHCP refresh,
        //    fires when gateway changes, and fires on delete.
        let def_gw1 = build_route_msg(TestRoute {
            nlmsg_type: libc::RTM_NEWROUTE,
            family: libc::AF_INET as u8,
            dst_len: 0,
            table_u8: libc::RT_TABLE_MAIN,
            ext_table: None,
            rtm_type: libc::RTN_UNICAST,
            rtm_flags: 0,
            oif: 2,
            priority: 100,
            gateway: &[192, 168, 1, 1],
        });
        let def_gw2 = build_route_msg(TestRoute {
            nlmsg_type: libc::RTM_NEWROUTE,
            family: libc::AF_INET as u8,
            dst_len: 0,
            table_u8: libc::RT_TABLE_MAIN,
            ext_table: None,
            rtm_type: libc::RTN_UNICAST,
            rtm_flags: 0,
            oif: 2,
            priority: 100,
            gateway: &[192, 168, 1, 254],
        });
        let del_gw2 = build_route_msg(TestRoute {
            nlmsg_type: libc::RTM_DELROUTE,
            family: libc::AF_INET as u8,
            dst_len: 0,
            table_u8: libc::RT_TABLE_MAIN,
            ext_table: None,
            rtm_type: libc::RTN_UNICAST,
            rtm_flags: 0,
            oif: 2,
            priority: 100,
            gateway: &[192, 168, 1, 254],
        });
        assert!(state.process_packet(&def_gw1));
        assert!(
            !state.process_packet(&def_gw1),
            "identical default route refresh must not fire"
        );
        assert!(state.process_packet(&def_gw2), "gateway change must fire");
        assert!(
            state.process_packet(&del_gw2),
            "default route removal must fire"
        );
        assert!(!state.process_packet(&del_gw2));

        // 7. Malformed / NOOP messages stay silent.
        assert!(!state.process_packet(&build_nlmsg(libc::NLMSG_NOOP as u16, &[])));
        assert!(!state.process_packet(&[0u8; 8]));
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn real_netlink_seeds_initial_state_cleanly() {
        let Ok(nl_fd) = linux::open_netlink_route_socket() else {
            return;
        };
        let (stop_rd, _stop_wr) = linux::make_stop_pipe().unwrap();
        let mut seq = 0u32;
        let mut buf = vec![0u8; 32 * 1024];
        let state = linux::seed_netlink_state(&nl_fd, &stop_rd, &mut seq, &mut buf);
        assert!(
            state.is_seeded(),
            "expected RTM_GETADDR and RTM_GETROUTE dumps to complete"
        );
    }

    #[cfg(target_os = "linux")]
    fn build_test_dbus_signal(
        serial: u32,
        path: &str,
        iface: &str,
        member: &str,
        sender: Option<&str>,
        sleeping: bool,
    ) -> Vec<u8> {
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
        push_str(&mut fields, 1, b'o', path);
        push_str(&mut fields, 2, b's', iface);
        push_str(&mut fields, 3, b's', member);
        if let Some(s) = sender {
            push_str(&mut fields, 7, b's', s);
        }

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

    #[cfg(target_os = "linux")]
    #[test]
    fn dbus_parser_checks_path_sender_and_error_replies() {
        let valid = build_test_dbus_signal(
            1,
            "/org/freedesktop/login1",
            "org.freedesktop.login1.Manager",
            "PrepareForSleep",
            Some(":1.4"),
            false,
        );
        assert_eq!(
            linux::try_parse_dbus_message(&valid),
            linux::DbusParse::Message {
                consumed: valid.len(),
                wake: true,
            }
        );

        let wrong_path = build_test_dbus_signal(
            2,
            "/org/example/fake",
            "org.freedesktop.login1.Manager",
            "PrepareForSleep",
            Some(":1.4"),
            false,
        );
        assert_eq!(
            linux::try_parse_dbus_message(&wrong_path),
            linux::DbusParse::Message {
                consumed: wrong_path.len(),
                wake: false,
            }
        );

        let missing_sender = build_test_dbus_signal(
            3,
            "/org/freedesktop/login1",
            "org.freedesktop.login1.Manager",
            "PrepareForSleep",
            None,
            false,
        );
        assert_eq!(
            linux::try_parse_dbus_message(&missing_sender),
            linux::DbusParse::Message {
                consumed: missing_sender.len(),
                wake: false,
            }
        );

        let wrong_sender = build_test_dbus_signal(
            4,
            "/org/freedesktop/login1",
            "org.freedesktop.login1.Manager",
            "PrepareForSleep",
            Some("org.example.Spoof"),
            false,
        );
        assert_eq!(
            linux::try_parse_dbus_message(&wrong_sender),
            linux::DbusParse::Message {
                consumed: wrong_sender.len(),
                wake: false,
            }
        );

        // Type-3 ERROR reply with ERROR_NAME (field 4) and REPLY_SERIAL (field 5).
        let mut fields = Vec::new();
        // Field 4: ERROR_NAME (string)
        fields.extend_from_slice(&[4, 1, b's', 0]);
        let err_name = b"org.freedesktop.DBus.Error.AccessDenied";
        fields.extend_from_slice(&(err_name.len() as u32).to_le_bytes());
        fields.extend_from_slice(err_name);
        fields.push(0);
        while !fields.len().is_multiple_of(8) {
            fields.push(0);
        }
        // Field 5: REPLY_SERIAL (u32 = 2, AddMatch)
        fields.extend_from_slice(&[5, 1, b'u', 0]);
        fields.extend_from_slice(&2u32.to_le_bytes());

        let mut err_msg = vec![b'l', 3, 0, 1];
        err_msg.extend_from_slice(&0u32.to_le_bytes());
        err_msg.extend_from_slice(&99u32.to_le_bytes());
        err_msg.extend_from_slice(&(fields.len() as u32).to_le_bytes());
        err_msg.extend_from_slice(&fields);
        while !err_msg.len().is_multiple_of(8) {
            err_msg.push(0);
        }
        assert_eq!(
            linux::try_parse_dbus_message(&err_msg),
            linux::DbusParse::Error {
                consumed: err_msg.len(),
                reply_serial: Some(2),
                error_name: Some("org.freedesktop.DBus.Error.AccessDenied".into()),
            }
        );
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
            s.write_all(&build_test_dbus_signal(
                10,
                "/org/freedesktop/login1",
                "org.freedesktop.login1.Manager",
                "PrepareForSleep",
                Some(":1.4"),
                true,
            ))
            .unwrap();
            s.write_all(&build_test_dbus_signal(
                11,
                "/org/freedesktop/login1",
                "org.freedesktop.login1.Manager",
                "PrepareForSleep",
                Some(":1.4"),
                false,
            ))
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
                    linux::DbusParse::Error {
                        reply_serial,
                        error_name,
                        ..
                    } => {
                        panic!(
                            "system D-Bus returned ERROR to serial {reply_serial:?}: {error_name:?}"
                        );
                    }
                    linux::DbusParse::Message { consumed, wake } => {
                        assert!(!wake);
                        buf.drain(..consumed);
                        if msg_type == Some(2) {
                            // METHOD_RETURN
                            method_returns += 1;
                        }
                    }
                }
            }
        }
        assert_eq!(method_returns, 2);
    }
}
