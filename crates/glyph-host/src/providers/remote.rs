//! Remote surfaces: `ssh -tt` terminals hosted in [`TerminalHub`] ([`spawn_remote_tty`]) and
//! [`RemoteStreamProvider`], a pixel stream backed by [`glyph_port::remote::RemoteStreamClient`].
//!
//! Wire framing uses `glyph_port::remote`'s `[len: u32 BE][kind: u8][body...]` codec (JSON
//! control packets capped at `MAX_REMOTE_JSON_BYTES`, compact binary headers for `Raw`/`Rle4`
//! frames). All framing, RLE4 decoding, and latest-frame coalescing run on `RemoteStreamClient`'s
//! background threads so the compositor UI thread never decodes frames or blocks on peer I/O.

use std::io::{self, Read, Write};
use std::path::PathBuf;
use std::sync::Arc;

use glyph_port::remote::{RemoteStreamClient, RemoteStreamEvent};
use glyph_port::{
    CompositorMessage, ContentKind, FrameEncoding, PixelFormat, PixelFrame, RemotePacket,
    SurfaceMessage, SurfaceMeta, SurfaceProvider,
};
use glyph_wm::SurfaceId;

use super::pixels::{validate_frame, AckMode, PixelSurface, MAX_PIXEL_DIM};
use super::terminal::{TerminalHub, TerminalProvider};

const MAX_SSH_HOST_LEN: usize = 255;

/// Validate an ssh destination (`[user@]host`): non-empty, allowed hostname/user characters
/// `[A-Za-z0-9._:@\-\[\]]` only, and no leading `-` on either the whole string or the host part
/// after `@` (blocks OpenSSH `-oProxyCommand=...` and `ProxyCommand` `%h`/`%r` metacharacters).
pub fn validate_ssh_host(host: &str) -> Result<&str, String> {
    if host.is_empty() {
        return Err("remote tty: empty host".to_owned());
    }
    if host.len() > MAX_SSH_HOST_LEN {
        return Err("remote tty: host name too long".to_owned());
    }
    if host.starts_with('-') {
        return Err(format!("remote tty: host {host:?} may not start with '-'"));
    }
    if !host.bytes().all(|b| {
        b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b':' | b'@' | b'-' | b'[' | b']')
    }) {
        return Err(format!(
            "remote tty: host {host:?} contains disallowed characters"
        ));
    }
    if let Some((user, hostname)) = host.split_once('@') {
        if user.is_empty() || hostname.is_empty() || hostname.contains('@') {
            return Err(format!("remote tty: malformed user@host {host:?}"));
        }
        if hostname.starts_with('-') {
            return Err(format!(
                "remote tty: hostname part of {host:?} may not start with '-'"
            ));
        }
    }
    Ok(host)
}

/// `ssh -tt -- <host> [command...]`; `--` ends ssh's options before the destination.
pub fn remote_tty_argv(host: &str, command: Option<&[String]>) -> Result<Vec<String>, String> {
    let host = validate_ssh_host(host)?;
    let mut argv = vec![
        "ssh".to_owned(),
        "-tt".to_owned(),
        "--".to_owned(),
        host.to_owned(),
    ];
    if let Some(cmd) = command {
        argv.extend(cmd.iter().cloned());
    }
    Ok(argv)
}

/// Launch `ssh -tt <host> [command...]` as a terminal in `hub`.
pub fn spawn_remote_tty(
    hub: &mut TerminalHub,
    alloc_surface: &mut impl FnMut() -> SurfaceId,
    host: &str,
    command: Option<Vec<String>>,
    title: Option<String>,
) -> Result<TerminalProvider, String> {
    let argv = remote_tty_argv(host, command.as_deref())?;
    let title = title
        .filter(|t| !t.trim().is_empty())
        .unwrap_or_else(|| format!("ssh {host}"));
    hub.spawn_terminal(alloc_surface, Some(title), Some(argv))
}

/// A remote stream endpoint.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum RemoteAddr {
    /// `host:port`.
    Tcp(String),
    /// `unix:/path` or a bare absolute `/path`.
    Unix(PathBuf),
}

pub fn parse_remote_addr(addr: &str) -> Result<RemoteAddr, String> {
    let addr = addr.trim();
    if let Some(path) = addr.strip_prefix("unix:") {
        if path.is_empty() {
            return Err("remote stream: empty unix socket path".to_owned());
        }
        return Ok(RemoteAddr::Unix(PathBuf::from(path)));
    }
    if addr.starts_with('/') {
        return Ok(RemoteAddr::Unix(PathBuf::from(addr)));
    }
    match addr.rsplit_once(':') {
        Some((host, port)) if !host.is_empty() && port.parse::<u16>().is_ok() => {
            Ok(RemoteAddr::Tcp(addr.to_owned()))
        }
        _ => Err(format!(
            "remote stream: {addr:?} is neither host:port, unix:/path nor /path"
        )),
    }
}

/// Write one length-prefixed packet using `glyph_port::remote`'s canonical wire codec.
pub fn write_packet(w: &mut impl Write, packet: &RemotePacket) -> io::Result<()> {
    glyph_port::remote::write_packet(w, packet).map_err(io::Error::other)
}

/// Read one length-prefixed packet using `glyph_port::remote`'s canonical wire codec;
/// `Ok(None)` on a clean end of stream between packets.
pub fn read_packet(r: &mut impl Read) -> io::Result<Option<RemotePacket>> {
    struct PrefixReader<'a, R> {
        first: Option<u8>,
        inner: &'a mut R,
    }
    impl<R: Read> Read for PrefixReader<'_, R> {
        fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
            if buf.is_empty() {
                return Ok(0);
            }
            if let Some(b) = self.first.take() {
                buf[0] = b;
                return Ok(1);
            }
            self.inner.read(buf)
        }
    }
    let mut first = [0u8; 1];
    loop {
        match r.read(&mut first) {
            Ok(0) => return Ok(None),
            Ok(_) => break,
            Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
            Err(e) => return Err(e),
        }
    }
    let mut prefixed = PrefixReader {
        first: Some(first[0]),
        inner: r,
    };
    glyph_port::remote::read_packet(&mut prefixed)
        .map(Some)
        .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))
}

/// Expand `Rle4` runs (`[count 1..=255, 4 pixel bytes]`) via `glyph_port::remote::decode_rle4`.
pub fn decode_rle4(payload: &[u8], expected: usize) -> Result<Vec<u8>, String> {
    glyph_port::remote::decode_rle4(payload, expected)
}

/// Decode a `RemotePacket::Frame` body into a tightly packed [`PixelFrame`].
pub fn decode_remote_frame(
    width: u32,
    height: u32,
    format: PixelFormat,
    premultiplied: bool,
    encoding: FrameEncoding,
    payload: Vec<u8>,
) -> Result<PixelFrame, String> {
    if width == 0 || height == 0 || width > MAX_PIXEL_DIM || height > MAX_PIXEL_DIM {
        return Err(format!("remote frame {width}x{height} out of range"));
    }
    let expected = width as usize * height as usize * 4;
    let data = match encoding {
        FrameEncoding::Raw => {
            if payload.len() != expected {
                return Err(format!(
                    "raw frame {} bytes, {width}x{height} needs {expected}",
                    payload.len()
                ));
            }
            payload
        }
        FrameEncoding::Rle4 => decode_rle4(&payload, expected)?,
    };
    let frame = PixelFrame {
        width,
        height,
        stride: width * 4,
        format,
        premultiplied,
        data,
    };
    validate_frame(&frame)?;
    Ok(frame)
}

/// A remote pixel stream presented as an [`ContentKind::ExternalTexture`] surface.
///
/// Wraps [`glyph_port::remote::RemoteStreamClient`]: all transport I/O, framing, RLE4 decoding,
/// and latest-frame coalescing run off the UI thread.
pub struct RemoteStreamProvider {
    surface_id: SurfaceId,
    addr: String,
    meta: SurfaceMeta,
    pixels: PixelSurface,
    client: RemoteStreamClient,
    connected: bool,
    meta_dirty: bool,
    registered_emitted: bool,
    closed: bool,
    unregister_emitted: bool,
}

impl RemoteStreamProvider {
    /// Start connecting to `addr` in the background; the window opens at once and closes
    /// itself (Unregister) if the connection fails or ends.
    pub fn connect(
        surface_id: SurfaceId,
        texture_id: u64,
        addr: &str,
        title: Option<String>,
        wake: Arc<dyn Fn() + Send + Sync>,
    ) -> Result<Self, String> {
        let _ = parse_remote_addr(addr)?;
        let client = RemoteStreamClient::connect_background(addr, wake)?;
        let title = title
            .filter(|t| !t.trim().is_empty())
            .unwrap_or_else(|| format!("remote {}", addr.trim()));
        Ok(Self {
            surface_id,
            addr: addr.trim().to_owned(),
            meta: SurfaceMeta {
                title,
                app_id: "glyph.remote-stream".to_owned(),
                kind: ContentKind::ExternalTexture,
                ..SurfaceMeta::default()
            },
            pixels: PixelSurface::new(texture_id, AckMode::NextFrame),
            client,
            connected: false,
            meta_dirty: false,
            registered_emitted: false,
            closed: false,
            unregister_emitted: false,
        })
    }

    #[must_use]
    pub fn addr(&self) -> &str {
        &self.addr
    }

    #[must_use]
    pub fn is_connected(&self) -> bool {
        self.connected && !self.closed
    }

    #[must_use]
    pub fn pixels(&self) -> &PixelSurface {
        &self.pixels
    }

    pub fn pixels_mut(&mut self) -> &mut PixelSurface {
        &mut self.pixels
    }

    fn send(&self, packet: RemotePacket) {
        if !self.closed {
            let _ = self.client.send(packet);
        }
    }
}

impl SurfaceProvider for RemoteStreamProvider {
    fn surface_id(&self) -> SurfaceId {
        self.surface_id
    }

    fn meta(&self) -> &SurfaceMeta {
        &self.meta
    }

    fn poll(&mut self, _dt_secs: f32) -> Vec<SurfaceMessage> {
        let mut out = Vec::new();
        if !self.registered_emitted {
            self.registered_emitted = true;
            out.push(SurfaceMessage::Register {
                surface: self.surface_id,
                meta: self.meta.clone(),
            });
        }
        for ev in self.client.drain_events() {
            match ev {
                RemoteStreamEvent::Connected => {
                    self.connected = true;
                    let (w, h) = self.pixels.expect_px();
                    if w > 0 && h > 0 {
                        self.send(RemotePacket::Configure {
                            width: w,
                            height: h,
                        });
                    }
                }
                RemoteStreamEvent::Hello { meta, .. } => {
                    if !meta.title.trim().is_empty() && meta.title != self.meta.title {
                        self.meta.title = meta.title;
                        self.meta_dirty = true;
                    }
                }
                RemoteStreamEvent::Frame { frame, .. } => match validate_frame(&frame) {
                    Ok(()) => self.pixels.push_frame(frame, None),
                    Err(err) => {
                        log::warn!("glyph-host: remote stream {} bad frame: {err}", self.addr);
                    }
                },
                RemoteStreamEvent::Pong { .. } => {}
                RemoteStreamEvent::Closed { reason } => {
                    if let Some(reason) = reason {
                        log::info!("glyph-host: remote stream {} closed: {reason}", self.addr);
                    }
                    self.closed = true;
                }
            }
        }
        if self.meta_dirty {
            self.meta_dirty = false;
            out.push(SurfaceMessage::UpdateMeta {
                surface: self.surface_id,
                title: Some(self.meta.title.clone()),
                urgent: None,
                constraints: None,
            });
        }
        if let Some(commit) = self.pixels.poll_commit(self.surface_id) {
            out.push(commit);
        }
        if self.closed && !self.unregister_emitted {
            self.unregister_emitted = true;
            out.push(SurfaceMessage::Unregister {
                surface: self.surface_id,
            });
        }
        out
    }

    fn handle_message(&mut self, msg: CompositorMessage) {
        if self.closed {
            return;
        }
        match msg {
            CompositorMessage::Configure { configure, .. } => {
                self.pixels.configure(&configure);
                let (width, height) = self.pixels.expect_px();
                self.send(RemotePacket::Configure { width, height });
            }
            CompositorMessage::Input { event, .. } => self.send(RemotePacket::Input { event }),
            CompositorMessage::CloseRequested { .. } => {
                self.send(RemotePacket::Close);
                self.closed = true;
                self.unregister_emitted = true;
            }
            CompositorMessage::Focus { .. } | CompositorMessage::Visibility { .. } => {}
        }
    }

    fn external_texture(&self) -> Option<glyph_port::ExternalTextureDesc> {
        self.pixels.external_texture()
    }

    fn take_pixel_frame(&mut self) -> Option<PixelFrame> {
        self.pixels.take_frame()
    }
}

#[cfg(test)]
mod tests {
    use std::io::Cursor;
    use std::os::unix::net::UnixListener;
    use std::sync::{mpsc, Mutex};
    use std::time::Duration;

    use glyph_port::{Modifiers, SurfaceInput, MAX_REMOTE_PACKET_BYTES, REMOTE_PROTOCOL_VERSION};
    use glyph_wm::{ConfigureSerial, WindowConfigure, WindowStateFlags};

    use super::*;

    #[test]
    fn remote_tty_refuses_option_injection_and_passes_double_dash() {
        assert!(validate_ssh_host("-oProxyCommand=touch /tmp/pwned").is_err());
        assert!(validate_ssh_host("user@-evil").is_err());
        assert!(validate_ssh_host("host;id").is_err());
        assert!(validate_ssh_host("host$(id)").is_err());
        assert!(validate_ssh_host("host`id`").is_err());
        assert!(remote_tty_argv("-oProxyCommand=sh", None).is_err());
        assert!(validate_ssh_host("").is_err());
        assert!(validate_ssh_host("host name").is_err());
        assert!(validate_ssh_host("host\nname").is_err());
        assert!(validate_ssh_host(&"a".repeat(300)).is_err());
        assert_eq!(validate_ssh_host("alice@box"), Ok("alice@box"));
        assert_eq!(
            validate_ssh_host("build-01.example"),
            Ok("build-01.example")
        );

        let argv = remote_tty_argv("user@box", Some(&["htop".to_owned()])).expect("argv");
        assert_eq!(argv, vec!["ssh", "-tt", "--", "user@box", "htop"]);
        assert_eq!(
            remote_tty_argv("box", None).expect("argv"),
            vec!["ssh", "-tt", "--", "box"]
        );

        let mut hub = TerminalHub::offline("test-ns");
        let mut next = 1u64;
        let mut alloc = || {
            let id = SurfaceId(next);
            next += 1;
            id
        };
        assert!(spawn_remote_tty(&mut hub, &mut alloc, "-oProxyCommand=x", None, None).is_err());
        let p = spawn_remote_tty(&mut hub, &mut alloc, "box", None, None).expect("offline tty");
        assert_eq!(p.meta().title, "ssh box");
    }

    #[test]
    fn remote_addr_parsing() {
        assert_eq!(
            parse_remote_addr("unix:/run/x.sock"),
            Ok(RemoteAddr::Unix(PathBuf::from("/run/x.sock")))
        );
        assert_eq!(
            parse_remote_addr("/run/x.sock"),
            Ok(RemoteAddr::Unix(PathBuf::from("/run/x.sock")))
        );
        assert_eq!(
            parse_remote_addr("10.0.0.2:7000"),
            Ok(RemoteAddr::Tcp("10.0.0.2:7000".to_owned()))
        );
        assert!(parse_remote_addr("unix:").is_err());
        assert!(parse_remote_addr("nohostport").is_err());
        assert!(parse_remote_addr("host:notaport").is_err());
        assert!(parse_remote_addr(":80").is_err());
    }

    #[test]
    fn packet_framing_roundtrip_and_limits() {
        let packets = vec![
            RemotePacket::Ping { nonce: 9 },
            RemotePacket::Frame {
                serial: 1,
                width: 1,
                height: 1,
                format: PixelFormat::Rgba8,
                premultiplied: false,
                encoding: FrameEncoding::Raw,
                payload: vec![1, 2, 3, 4],
            },
            RemotePacket::Close,
        ];
        let mut wire = Vec::new();
        for p in &packets {
            write_packet(&mut wire, p).expect("write");
        }
        let mut r = Cursor::new(wire.clone());
        for p in &packets {
            assert_eq!(read_packet(&mut r).expect("read").as_ref(), Some(p));
        }
        assert!(read_packet(&mut r).expect("eof").is_none());

        // Truncated mid-header and mid-payload are errors, not clean EOFs.
        assert!(read_packet(&mut Cursor::new(wire[..2].to_vec())).is_err());
        assert!(read_packet(&mut Cursor::new(wire[..6].to_vec())).is_err());
        // Oversized and zero lengths are refused before allocating.
        let huge = (MAX_REMOTE_PACKET_BYTES as u32 + 1).to_be_bytes();
        assert!(read_packet(&mut Cursor::new(huge.to_vec())).is_err());
        assert!(read_packet(&mut Cursor::new(vec![0, 0, 0, 0])).is_err());
    }

    #[test]
    fn rle4_and_raw_frame_decoding() {
        let rle = [2, 1, 2, 3, 4, 1, 9, 9, 9, 9];
        let px = decode_rle4(&rle, 12).expect("rle");
        assert_eq!(px, vec![1, 2, 3, 4, 1, 2, 3, 4, 9, 9, 9, 9]);
        assert!(decode_rle4(&rle, 8).is_err());
        assert!(decode_rle4(&rle, 16).is_err());
        assert!(decode_rle4(&[0, 1, 2, 3, 4], 4).is_err());
        assert!(decode_rle4(&[1, 2, 3], 4).is_err());

        let f = decode_remote_frame(
            3,
            1,
            PixelFormat::Bgra8,
            true,
            FrameEncoding::Rle4,
            rle.to_vec(),
        )
        .expect("frame");
        assert_eq!((f.width, f.height, f.stride), (3, 1, 12));
        assert!(decode_remote_frame(
            2,
            1,
            PixelFormat::Rgba8,
            false,
            FrameEncoding::Raw,
            vec![0; 7]
        )
        .is_err());
        assert!(decode_remote_frame(
            MAX_PIXEL_DIM + 1,
            1,
            PixelFormat::Rgba8,
            false,
            FrameEncoding::Raw,
            Vec::new()
        )
        .is_err());
    }

    /// Drive a provider against an in-process Unix-socket producer. Waits are on the
    /// provider's wake signal (bounded), never on wall-clock sleeps.
    #[test]
    fn remote_stream_provider_end_to_end_over_unix_socket() {
        let dir = std::env::temp_dir().join(format!("glyph-host-rs-{}", std::process::id()));
        std::fs::create_dir_all(&dir).expect("mkdir");
        let path = dir.join("r.sock");
        let _ = std::fs::remove_file(&path);
        let listener = UnixListener::bind(&path).expect("bind");

        let producer = std::thread::spawn(move || {
            let (mut s, _) = listener.accept().expect("accept");
            write_packet(
                &mut s,
                &RemotePacket::Hello {
                    version: REMOTE_PROTOCOL_VERSION,
                    meta: SurfaceMeta {
                        title: "remote plasma".to_owned(),
                        ..SurfaceMeta::default()
                    },
                },
            )
            .expect("hello");
            // Ping ahead of the frame: packets drain in order, so once the frame is seen the
            // Pong has been queued.
            write_packet(&mut s, &RemotePacket::Ping { nonce: 5 }).expect("ping");
            write_packet(
                &mut s,
                &RemotePacket::Frame {
                    serial: 11,
                    width: 2,
                    height: 2,
                    format: PixelFormat::Bgra8,
                    premultiplied: true,
                    encoding: FrameEncoding::Rle4,
                    payload: vec![4, 10, 20, 30, 255],
                },
            )
            .expect("frame");
            // Collect what the host sends until it closes.
            let mut got = Vec::new();
            while let Ok(Some(p)) = read_packet(&mut s) {
                let done = matches!(p, RemotePacket::Close);
                got.push(p);
                if done {
                    break;
                }
            }
            got
        });

        let (wake_tx, wake_rx) = mpsc::channel::<()>();
        let wake_tx = Mutex::new(wake_tx);
        let wake: Arc<dyn Fn() + Send + Sync> = Arc::new(move || {
            let _ = wake_tx.lock().expect("wake lock").send(());
        });
        let addr = format!("unix:{}", path.display());
        let mut p =
            RemoteStreamProvider::connect(SurfaceId(70), 700, &addr, None, wake).expect("connect");
        p.handle_message(CompositorMessage::Configure {
            surface: SurfaceId(70),
            configure: WindowConfigure {
                serial: ConfigureSerial(1),
                width: 320.0,
                height: 240.0,
                depth: 0.0,
                flags: WindowStateFlags::default(),
            },
        });

        let mut msgs = Vec::new();
        let mut frame = None;
        while frame.is_none()
            || !msgs
                .iter()
                .any(|m| matches!(m, SurfaceMessage::UpdateMeta { .. }))
        {
            wake_rx
                .recv_timeout(Duration::from_secs(10))
                .expect("remote stream event");
            msgs.extend(p.poll(0.0));
            if frame.is_none() {
                frame = p.take_pixel_frame();
            }
        }
        assert!(p.is_connected());
        assert!(msgs
            .iter()
            .any(|m| matches!(m, SurfaceMessage::UpdateMeta { title: Some(t), .. } if t == "remote plasma")));
        assert!(msgs.iter().any(|m| matches!(
            m,
            SurfaceMessage::Commit {
                ack_configure: Some(ConfigureSerial(1)),
                ..
            }
        )));
        let frame = frame.expect("decoded frame");
        assert_eq!(frame.data, [10, 20, 30, 255].repeat(4));

        p.handle_message(CompositorMessage::Input {
            surface: SurfaceId(70),
            event: SurfaceInput::Key {
                key: "q".to_owned(),
                code: Some("KeyQ".to_owned()),
                text: Some("q".to_owned()),
                pressed: true,
                mods: Modifiers::default(),
            },
        });
        p.handle_message(CompositorMessage::CloseRequested {
            surface: SurfaceId(70),
        });
        let got = producer.join().expect("producer");
        assert!(matches!(
            got.first(),
            Some(RemotePacket::Configure {
                width: 320,
                height: 240
            })
        ));
        assert!(got.contains(&RemotePacket::Ack { serial: 11 }));
        assert!(got.contains(&RemotePacket::Pong { nonce: 5 }));
        assert!(got.iter().any(|p| matches!(p, RemotePacket::Input { .. })));
        assert_eq!(got.last(), Some(&RemotePacket::Close));
        drop(p);
        let _ = std::fs::remove_file(&path);
        let _ = std::fs::remove_dir(&dir);
    }

    #[test]
    fn remote_stream_connect_failure_unregisters() {
        let (wake_tx, wake_rx) = mpsc::channel::<()>();
        let wake_tx = Mutex::new(wake_tx);
        let wake: Arc<dyn Fn() + Send + Sync> = Arc::new(move || {
            let _ = wake_tx.lock().expect("wake lock").send(());
        });
        let missing =
            std::env::temp_dir().join(format!("glyph-host-missing-{}.sock", std::process::id()));
        let mut p = RemoteStreamProvider::connect(
            SurfaceId(71),
            701,
            &missing.display().to_string(),
            Some("gone".to_owned()),
            wake,
        )
        .expect("parse ok");
        let mut msgs = p.poll(0.0);
        assert!(matches!(msgs[0], SurfaceMessage::Register { .. }));
        if !msgs
            .iter()
            .any(|m| matches!(m, SurfaceMessage::Unregister { .. }))
        {
            wake_rx
                .recv_timeout(Duration::from_secs(10))
                .expect("close event");
            msgs.extend(p.poll(0.0));
        }
        assert!(msgs
            .iter()
            .any(|m| matches!(m, SurfaceMessage::Unregister { .. })));
        assert!(
            RemoteStreamProvider::connect(SurfaceId(72), 702, "bogus", None, Arc::new(|| {}))
                .is_err()
        );
    }
}
