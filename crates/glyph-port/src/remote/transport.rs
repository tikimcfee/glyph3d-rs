//! Address validation, loopback-only TCP policy, Unix/TCP socket transport wrapper, and
//! shutdown-aware reader adapter.

use std::io::{ErrorKind, Read, Write};
use std::net::{IpAddr, Ipv6Addr, Shutdown, SocketAddr, TcpStream, ToSocketAddrs};
use std::os::unix::net::UnixStream;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use super::protocol::TCP_CONNECT_TIMEOUT;

/// Validate a remote stream endpoint address (`host:port`, `unix:/path`, or `/path`).
///
/// Unauthenticated TCP endpoints are restricted to loopback hosts (`localhost`, `127.0.0.0/8`,
/// `[::1]` / `::1`) until authenticated bus transport lands.
pub fn validate_remote_addr(addr: &str) -> Result<(), String> {
    let addr = addr.trim();
    if let Some(path) = addr.strip_prefix("unix:") {
        if path.is_empty() {
            return Err("remote stream: empty unix socket path".to_owned());
        }
        return Ok(());
    }
    if addr.starts_with('/') || addr.starts_with("./") {
        return Ok(());
    }
    let Some((host, port)) = addr.rsplit_once(':') else {
        return Err(format!(
            "remote stream: {addr:?} is neither host:port, unix:/path nor /path"
        ));
    };
    if host.is_empty() || port.parse::<u16>().is_err() {
        return Err(format!(
            "remote stream: {addr:?} is neither host:port, unix:/path nor /path"
        ));
    }
    if is_loopback_tcp_host(host) {
        Ok(())
    } else {
        Err(format!(
            "remote stream: non-loopback TCP endpoint {addr:?} is rejected by loopback-only policy \
             (only localhost, 127.0.0.0/8, and [::1] are allowed until authenticated bus transport lands)"
        ))
    }
}

fn is_loopback_tcp_host(host: &str) -> bool {
    if host.eq_ignore_ascii_case("localhost") {
        return true;
    }
    if host.starts_with('[') || host.ends_with(']') {
        return host
            .strip_prefix('[')
            .and_then(|rest| rest.strip_suffix(']'))
            .and_then(|inner| inner.parse::<Ipv6Addr>().ok())
            .is_some_and(|ip| ip.is_loopback());
    }
    host.parse::<IpAddr>()
        .ok()
        .is_some_and(|ip| ip.is_loopback())
}

pub(super) fn verify_loopback_addrs(
    addr: &str,
    addrs: impl IntoIterator<Item = SocketAddr>,
) -> Result<Vec<SocketAddr>, String> {
    let mut verified = Vec::new();
    for sa in addrs {
        if !sa.ip().is_loopback() {
            return Err(format!(
                "remote TCP endpoint {addr} resolved to non-loopback address {sa}; \
                 rejected by loopback-only policy until authenticated bus transport lands"
            ));
        }
        verified.push(sa);
    }
    if verified.is_empty() {
        return Err(format!("remote TCP endpoint {addr} resolved to no address"));
    }
    Ok(verified)
}

pub(super) enum RemoteTransport {
    Tcp(TcpStream),
    Unix(UnixStream),
}

impl RemoteTransport {
    pub(super) fn connect(addr: &str) -> Result<Self, String> {
        let addr = addr.trim();
        if let Some(unix_path) = addr.strip_prefix("unix:") {
            if unix_path.is_empty() {
                return Err("remote stream: empty unix socket path".to_owned());
            }
            let stream = UnixStream::connect(unix_path)
                .map_err(|e| format!("failed connecting to remote Unix socket {unix_path}: {e}"))?;
            local_sock::verify_peer_uid(&stream, local_sock::current_euid()).map_err(|e| {
                let _ = stream.shutdown(Shutdown::Both);
                format!("remote Unix socket {unix_path} peer UID verification failed: {e}")
            })?;
            Ok(Self::Unix(stream))
        } else if addr.starts_with('/') || addr.starts_with("./") {
            let stream = UnixStream::connect(addr)
                .map_err(|e| format!("failed connecting to remote Unix socket {addr}: {e}"))?;
            local_sock::verify_peer_uid(&stream, local_sock::current_euid()).map_err(|e| {
                let _ = stream.shutdown(Shutdown::Both);
                format!("remote Unix socket {addr} peer UID verification failed: {e}")
            })?;
            Ok(Self::Unix(stream))
        } else {
            validate_remote_addr(addr)?;
            let resolved: Vec<SocketAddr> = match addr.rsplit_once(':') {
                Some((host, port_str)) if !host.starts_with('[') && host.contains(':') => {
                    let ip = host
                        .parse::<Ipv6Addr>()
                        .map_err(|e| format!("invalid IPv6 address in {addr}: {e}"))?;
                    let port = port_str
                        .parse::<u16>()
                        .map_err(|e| format!("invalid port in {addr}: {e}"))?;
                    vec![SocketAddr::new(IpAddr::V6(ip), port)]
                }
                _ => addr
                    .to_socket_addrs()
                    .map_err(|e| format!("failed resolving remote TCP endpoint {addr}: {e}"))?
                    .collect(),
            };
            let addrs = verify_loopback_addrs(addr, resolved)?;
            let mut last_err = format!("remote TCP endpoint {addr} resolved to no address");
            for sa in addrs {
                match TcpStream::connect_timeout(&sa, TCP_CONNECT_TIMEOUT) {
                    Ok(stream) => {
                        let _ = stream.set_nodelay(true);
                        return Ok(Self::Tcp(stream));
                    }
                    Err(e) => {
                        last_err = format!("failed connecting to remote TCP endpoint {addr}: {e}");
                    }
                }
            }
            Err(last_err)
        }
    }

    pub(super) fn try_clone(&self) -> std::io::Result<Self> {
        match self {
            Self::Tcp(s) => s.try_clone().map(Self::Tcp),
            Self::Unix(s) => s.try_clone().map(Self::Unix),
        }
    }

    pub(super) fn set_read_timeout(&self, dur: Option<Duration>) -> std::io::Result<()> {
        match self {
            Self::Tcp(s) => s.set_read_timeout(dur),
            Self::Unix(s) => s.set_read_timeout(dur),
        }
    }

    pub(super) fn set_write_timeout(&self, dur: Option<Duration>) -> std::io::Result<()> {
        match self {
            Self::Tcp(s) => s.set_write_timeout(dur),
            Self::Unix(s) => s.set_write_timeout(dur),
        }
    }

    pub(super) fn shutdown(&self, how: Shutdown) -> std::io::Result<()> {
        match self {
            Self::Tcp(s) => s.shutdown(how),
            Self::Unix(s) => s.shutdown(how),
        }
    }
}

impl Read for RemoteTransport {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        match self {
            Self::Tcp(s) => s.read(buf),
            Self::Unix(s) => s.read(buf),
        }
    }
}

impl Write for RemoteTransport {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        match self {
            Self::Tcp(s) => s.write(buf),
            Self::Unix(s) => s.write(buf),
        }
    }

    fn flush(&mut self) -> std::io::Result<()> {
        match self {
            Self::Tcp(s) => s.flush(),
            Self::Unix(s) => s.flush(),
        }
    }
}

pub(super) struct ShutdownReader<'a> {
    pub(super) inner: RemoteTransport,
    pub(super) shutdown: &'a AtomicBool,
}

impl Read for ShutdownReader<'_> {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        loop {
            if self.shutdown.load(Ordering::Acquire) {
                // Never return ErrorKind::Interrupted here: Read::read_exact retries EINTR forever.
                return Err(std::io::Error::new(
                    ErrorKind::ConnectionAborted,
                    "remote stream client shutting down",
                ));
            }
            match self.inner.read(buf) {
                Err(e) if matches!(e.kind(), ErrorKind::WouldBlock | ErrorKind::TimedOut) => {
                    continue;
                }
                Err(e) if e.kind() == ErrorKind::Interrupted => continue,
                other => return other,
            }
        }
    }
}
