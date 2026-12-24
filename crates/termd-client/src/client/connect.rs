//! [`Termd`] connection ownership, local daemon spawning, `stream.sock` bus dial, and
//! `HELLO`/`WELCOME` handshake.

use super::handle::TermdHandle;
use super::reader::{read_next_frame, reader_loop};
use super::state::Shared;
use super::types::{BusDialError, ConnectOptions, Error, Event};
use crate::frame::{self, ty, Frame, FrameDecoder};
use crate::msg::{Hello, Welcome, PROTO};
use crate::paths::{self, Target};
use std::io::{self, Read, Write};
use std::net::Shutdown;
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::{mpsc, Arc};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

/// Read/write timeout during the initial `stream.sock` `dial` + `HELLO`/`WELCOME` handshake
/// (exceeds `stream.sock`'s 10 s dial cap so the bus's structured `timeout` JSON reply arrives
/// cleanly).
const BUS_DIAL_HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(15);

pub(super) type Dialed = (UnixStream, FrameDecoder, Welcome);

/// Live client connection to `g3d-termd` owning the event receiver and reader thread.
pub struct Termd {
    pub(super) handle: TermdHandle,
    events_rx: mpsc::Receiver<Event>,
    reader_thread: Option<JoinHandle<()>>,
}

impl std::ops::Deref for Termd {
    type Target = TermdHandle;

    fn deref(&self) -> &Self::Target {
        &self.handle
    }
}

impl Drop for Termd {
    fn drop(&mut self) {
        self.handle.shared.shut_down();
        if let Some(join) = self.reader_thread.take() {
            let _ = join.join();
        }
    }
}

impl Termd {
    /// Connects to `target`; if nothing listens, starts `g3d-termd` (`--ns <ns> --daemon` or
    /// `--socket <path> --daemon`) and retries until it answers.
    pub fn connect_or_start(
        target: &Target,
        client_name: &str,
        wake: Box<dyn Fn() + Send>,
    ) -> Result<Termd, Error> {
        Self::connect_or_start_with(target, client_name, ConnectOptions::default(), wake)
    }

    /// Connects to `target` with custom [`ConnectOptions`], starting `g3d-termd` if not running.
    pub fn connect_or_start_with(
        target: &Target,
        client_name: &str,
        options: ConnectOptions,
        wake: Box<dyn Fn() + Send>,
    ) -> Result<Termd, Error> {
        if target.bus_stream_target().is_some() {
            return Err(Error::Start(
                "cannot spawn local g3d-termd for Target::BusStream; use Termd::connect_with"
                    .into(),
            ));
        }
        let socket_path = target.resolve_socket().map_err(Error::Start)?;
        match dial_once(target, &socket_path, client_name) {
            Ok((sock, decoder, welcome)) => {
                return Self::spawn_session(
                    target.clone(),
                    client_name,
                    options,
                    sock,
                    decoder,
                    welcome,
                    wake,
                );
            }
            Err(err) if err.is_not_running() => {}
            Err(err) => return Err(err),
        }

        let (bin, output) = Self::start_daemon(target, &options)?;
        let stderr_msg = String::from_utf8_lossy(&output.stderr).trim().to_owned();

        let deadline = Instant::now() + options.startup_timeout;
        let mut sleep_dur = Duration::from_millis(20);
        loop {
            match dial_once(target, &socket_path, client_name) {
                Ok((sock, decoder, welcome)) => {
                    return Self::spawn_session(
                        target.clone(),
                        client_name,
                        options,
                        sock,
                        decoder,
                        welcome,
                        wake,
                    );
                }
                Err(err) if err.is_not_running() && Instant::now() < deadline => {
                    thread::sleep(sleep_dur);
                    sleep_dur = (sleep_dur * 2).min(Duration::from_millis(200));
                }
                Err(err) => {
                    let log = target.log_path();
                    let log_tail = std::fs::read_to_string(&log)
                        .map(|contents| {
                            let mut lines: Vec<&str> = contents.lines().rev().take(10).collect();
                            lines.reverse();
                            lines.join("\n")
                        })
                        .unwrap_or_default();
                    let stderr_note = if stderr_msg.is_empty() {
                        String::new()
                    } else {
                        format!(" ({stderr_msg})")
                    };
                    return Err(Error::Start(format!(
                        "termd did not come up at {} ({err}); {} exited {}{stderr_note}; log {}:\n{log_tail}",
                        socket_path.display(),
                        bin.display(),
                        output.status,
                        log.display(),
                    )));
                }
            }
        }
    }

    /// Runs `g3d-termd --daemon` for a local `target` and waits for that command (not the
    /// daemon) to exit. The holder binds its socket before it detaches, so once this returns
    /// `Ok` a fresh daemon is listening; a concurrent starter's daemon may still be binding.
    pub fn start_daemon(
        target: &Target,
        options: &ConnectOptions,
    ) -> Result<(PathBuf, std::process::Output), Error> {
        if target.bus_stream_target().is_some() {
            return Err(Error::Start(
                "cannot spawn local g3d-termd for Target::BusStream".into(),
            ));
        }
        let bin = match options.termd_bin.as_deref() {
            Some(explicit) => {
                if !explicit.is_file() {
                    return Err(Error::Start(format!(
                        "g3d-termd binary does not exist at {}",
                        explicit.display()
                    )));
                }
                explicit.to_path_buf()
            }
            None => paths::find_termd().map_err(Error::Start)?,
        };

        let mut cmd = Command::new(&bin);
        cmd.args(target.daemon_args());
        scrub_spawn_env(&mut cmd);
        if let Some(dir) = target.explicit_termd_dir() {
            cmd.env("G3D_TERMD_DIR", dir);
        }
        let output = cmd
            .output()
            .map_err(|err| Error::Start(format!("failed to execute {}: {err}", bin.display())))?;
        Ok((bin, output))
    }

    /// Connects to an already-running daemon (or `Target::BusStream`) without starting one.
    pub fn connect(
        target: &Target,
        client_name: &str,
        wake: Box<dyn Fn() + Send>,
    ) -> Result<Termd, Error> {
        Self::connect_with(target, client_name, ConnectOptions::default(), wake)
    }

    /// Connects to an already-running daemon (or `Target::BusStream`) with custom [`ConnectOptions`].
    pub fn connect_with(
        target: &Target,
        client_name: &str,
        options: ConnectOptions,
        wake: Box<dyn Fn() + Send>,
    ) -> Result<Termd, Error> {
        let socket_path = target.resolve_socket().map_err(Error::Start)?;
        let (sock, decoder, welcome) = dial_once(target, &socket_path, client_name)?;
        Self::spawn_session(
            target.clone(),
            client_name,
            options,
            sock,
            decoder,
            welcome,
            wake,
        )
    }

    /// Returns a `Clone + Send + Sync` handle for issuing requests from other threads.
    pub fn handle(&self) -> TermdHandle {
        self.handle.clone()
    }

    /// Ordered stream of everything `g3d-termd` sends that is not a `REPLY`.
    pub fn events(&self) -> &mpsc::Receiver<Event> {
        &self.events_rx
    }

    fn spawn_session(
        target: Target,
        client_name: &str,
        options: ConnectOptions,
        reader_sock: UnixStream,
        decoder: FrameDecoder,
        welcome: Welcome,
        wake: Box<dyn Fn() + Send>,
    ) -> Result<Termd, Error> {
        let writer_sock = reader_sock.try_clone()?;
        let ctl_sock = reader_sock.try_clone()?;
        let shared = Arc::new(Shared::new(
            writer_sock,
            ctl_sock,
            welcome,
            options.request_timeout,
        ));

        let (events_tx, events_rx) = mpsc::channel();
        let reader_shared = Arc::clone(&shared);
        let client_label = client_name.to_owned();
        let reader_thread = thread::Builder::new()
            .name("termd-reader".into())
            .spawn(move || {
                reader_loop(
                    reader_shared,
                    target,
                    client_label,
                    reader_sock,
                    decoder,
                    events_tx,
                    wake,
                );
            })
            .map_err(Error::Io)?;

        Ok(Termd {
            handle: TermdHandle::new(shared),
            events_rx,
            reader_thread: Some(reader_thread),
        })
    }
}

fn scrub_spawn_env(cmd: &mut Command) {
    cmd.env_remove("G3D_TERMD_SOCKET");
    cmd.env_remove("G3D_TERMD_ID");
    for (key, _) in std::env::vars_os() {
        if let Some(name) = key.to_str() {
            if name.starts_with("G3D_RELAY_") {
                cmd.env_remove(name);
            }
        }
    }
    if std::env::var_os("PATH").is_none_or(|p| p.is_empty()) {
        cmd.env("PATH", "/usr/bin:/bin:/usr/sbin:/sbin");
    }
}

/// Reads one newline-terminated UTF-8 line from `sock` one byte at a time so zero post-`\n`
/// `g3d-termd` binary frame bytes are consumed before [`FrameDecoder`] takes over.
pub(super) fn read_json_line_exact(sock: &mut UnixStream) -> Result<Vec<u8>, Error> {
    let mut line = Vec::with_capacity(128);
    let mut byte = [0u8; 1];
    loop {
        match sock.read(&mut byte) {
            Ok(0) => {
                return Err(Error::Io(io::Error::new(
                    io::ErrorKind::UnexpectedEof,
                    "stream.sock closed before dial reply",
                )));
            }
            Ok(_) => {
                if byte[0] == b'\n' {
                    return Ok(line);
                }
                if line.len() >= agent_dp_wire::MAX_PREAMBLE_LINE {
                    return Err(Error::Protocol(format!(
                        "stream.sock dial reply exceeded {} bytes",
                        agent_dp_wire::MAX_PREAMBLE_LINE
                    )));
                }
                line.push(byte[0]);
            }
            Err(err) if err.kind() == io::ErrorKind::Interrupted => continue,
            Err(err) => return Err(Error::Io(err)),
        }
    }
}

/// Runs the 1-line JSON `dial` handshake on an already-connected `stream.sock` `UnixStream`.
fn perform_bus_stream_dial(sock: &mut UnixStream, host: &str, ns: &str) -> Result<(), Error> {
    let req = agent_dp_wire::StreamSockReq::Dial {
        host: host.to_owned(),
        service: format!("termd/{ns}"),
    };
    let mut line = serde_json::to_vec(&req)
        .map_err(|err| Error::Protocol(format!("bus dial encode: {err}")))?;
    line.push(b'\n');
    sock.write_all(&line)?;

    let reply_bytes = read_json_line_exact(sock)?;
    let reply: agent_dp_wire::StreamOpenReply = serde_json::from_slice(&reply_bytes)
        .map_err(|err| Error::Protocol(format!("stream.sock dial reply JSON: {err}")))?;
    if reply.ok {
        return Ok(());
    }
    Err(Error::BusDial(BusDialError {
        code: if reply.code.is_empty() {
            "unknown".to_owned()
        } else {
            reply.code
        },
        message: reply.message,
    }))
}

/// Connects to `socket_path` after checking who owns its directory, and then who answered.
fn connect_checked(socket_path: &Path) -> Result<UnixStream, Error> {
    let uid = paths::current_uid();
    paths::check_socket_parent(socket_path, uid)?;
    let sock = UnixStream::connect(socket_path)?;
    if let Err(err) = paths::verify_peer_uid(&sock, uid) {
        let _ = sock.shutdown(Shutdown::Both);
        return Err(Error::Io(err));
    }
    Ok(sock)
}

/// Sends `HELLO` and returns the daemon's first frame. A refusal it sent before hanging up wins
/// over our failed write.
fn say_hello(
    sock: &mut UnixStream,
    decoder: &mut FrameDecoder,
    client_name: &str,
) -> Result<Frame, Error> {
    let hello = Hello {
        proto: PROTO,
        client: client_name.to_owned(),
    };
    let written = sock.write_all(&frame::encode_json(ty::HELLO, 0, &hello));
    match (read_next_frame(sock, decoder), written) {
        (Err(err @ Error::Wire(_)), _) => Err(err),
        (_, Err(write_err)) => Err(Error::Io(write_err)),
        (first_frame, Ok(())) => first_frame,
    }
}

/// Checks that `first_frame` is a `WELCOME` this client can talk to, and takes its frame limit.
fn accept_welcome(first_frame: &Frame, decoder: &mut FrameDecoder) -> Result<Welcome, Error> {
    if first_frame.ty != ty::WELCOME {
        return Err(Error::Protocol(format!(
            "expected WELCOME (0x81), got frame type {:#04x}",
            first_frame.ty
        )));
    }
    let welcome: Welcome = serde_json::from_slice(&first_frame.payload)
        .map_err(|err| Error::Protocol(format!("WELCOME JSON: {err}")))?;
    if welcome.proto[0] != PROTO[0] {
        return Err(Error::Protocol(format!(
            "unsupported daemon protocol major {}.{}",
            welcome.proto[0], welcome.proto[1]
        )));
    }
    if welcome.max_frame > 0 {
        decoder.set_max_frame(welcome.max_frame as usize);
    }
    Ok(welcome)
}

/// First connection to `target`: the optional `Target::BusStream` `dial` line, then the
/// `HELLO` / `WELCOME` handshake, all within one time limit.
fn dial_once(target: &Target, socket_path: &Path, client_name: &str) -> Result<Dialed, Error> {
    let mut sock = connect_checked(socket_path)?;
    let bus = target.bus_stream_target();
    let handshake_limit = Some(if bus.is_some() {
        BUS_DIAL_HANDSHAKE_TIMEOUT
    } else {
        Duration::from_secs(5)
    });
    let _ = sock.set_read_timeout(handshake_limit);
    let _ = sock.set_write_timeout(handshake_limit);
    if let Some((_, host, ns)) = bus {
        if let Err(err) = perform_bus_stream_dial(&mut sock, host, ns) {
            let _ = sock.shutdown(Shutdown::Both);
            return Err(err);
        }
    }
    let mut decoder = FrameDecoder::default();
    let first_frame = say_hello(&mut sock, &mut decoder, client_name);
    let _ = sock.set_read_timeout(None);
    let _ = sock.set_write_timeout(None);
    let welcome = accept_welcome(&first_frame?, &mut decoder)?;
    Ok((sock, decoder, welcome))
}

pub(super) enum DialOutcome {
    Connected(Box<Dialed>),
    Closed,
    Redial,
}

pub(super) fn dial_for_reconnect(
    shared: &Shared,
    target: &Target,
    socket_path: &Path,
    client_name: &str,
) -> Result<DialOutcome, Error> {
    if shared.dial_ctl.is_closed() {
        return Ok(DialOutcome::Closed);
    }
    let mut sock = connect_checked(socket_path)?;
    let ctl = sock.try_clone()?;
    if !shared.dial_ctl.begin_dial(ctl) {
        let _ = sock.shutdown(Shutdown::Both);
        return Ok(DialOutcome::Closed);
    }

    let dial_res = if let Some((_, host, ns)) = target.bus_stream_target() {
        let _ = sock.set_read_timeout(Some(BUS_DIAL_HANDSHAKE_TIMEOUT));
        let _ = sock.set_write_timeout(Some(BUS_DIAL_HANDSHAKE_TIMEOUT));
        let res = perform_bus_stream_dial(&mut sock, host, ns);
        let _ = sock.set_read_timeout(None);
        let _ = sock.set_write_timeout(None);
        res
    } else {
        Ok(())
    };

    let mut decoder = FrameDecoder::default();
    let first_frame = dial_res.and_then(|()| say_hello(&mut sock, &mut decoder, client_name));

    let (closed, redial) = shared.dial_ctl.finish_dial();
    if let Some(interrupted) = interrupted_dial(closed, redial) {
        let _ = sock.shutdown(Shutdown::Both);
        return Ok(interrupted);
    }
    let welcome = accept_welcome(&first_frame?, &mut decoder)?;
    Ok(DialOutcome::Connected(Box::new((sock, decoder, welcome))))
}

/// A close or redial that came during the dial wins over whatever the daemon answered: our side
/// of that socket is already shut down.
pub(super) fn interrupted_dial(closed: bool, redial: bool) -> Option<DialOutcome> {
    if closed {
        Some(DialOutcome::Closed)
    } else if redial {
        Some(DialOutcome::Redial)
    } else {
        None
    }
}
