//! Remote surfaces: terminals on other hosts hosted in [`TerminalHub`] ([`spawn_remote_tty`],
//! dialed through the local bus's `stream.sock`) and [`RemoteStreamProvider`], a pixel stream
//! backed by [`glyph_port::remote::RemoteStreamClient`].
//!
//! The pixel stream's wire codec, address rules and RLE4 decoding are `glyph_port::remote`'s
//! alone; framing, decoding and latest-frame coalescing run on `RemoteStreamClient`'s background
//! threads so the compositor UI thread never decodes frames or blocks on peer I/O.

use std::path::PathBuf;
use std::sync::Arc;

use glyph_port::remote::{validate_remote_addr, RemoteStreamClient, RemoteStreamEvent};
use glyph_port::{
    CompositorMessage, ContentKind, PixelFrame, RemotePacket, SurfaceMessage, SurfaceMeta,
    SurfaceProvider,
};
use glyph_wm::SurfaceId;

use super::pixels::{validate_frame, AckMode, PixelSurface};
use super::terminal::{TerminalHub, TerminalProvider};

/// Open a remote terminal at `dest` (`<host>`, `<host>/<ns>` or `<host>/<ns>/<terminal_id>`)
/// through the local bus's `stream.sock` ([`TerminalHub::spawn_remote`]).
pub fn spawn_remote_tty(
    hub: &mut TerminalHub,
    alloc_surface: &mut impl FnMut() -> SurfaceId,
    dest: &str,
    command: Option<Vec<String>>,
    title: Option<String>,
    bus_stream_socket: Option<PathBuf>,
) -> Result<TerminalProvider, String> {
    hub.spawn_remote(alloc_surface, dest, command, title, bus_stream_socket)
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
        validate_remote_addr(addr)?;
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
    use std::os::unix::net::UnixListener;
    use std::sync::{mpsc, Mutex};
    use std::time::Duration;

    use glyph_port::remote::{read_packet, write_packet};
    use glyph_port::{
        FrameEncoding, Modifiers, PixelFormat, SurfaceInput, REMOTE_PROTOCOL_VERSION,
    };
    use glyph_wm::{ConfigureSerial, WindowConfigure, WindowStateFlags};

    use super::super::terminal::{parse_remote_tty_target, DEFAULT_REMOTE_NAMESPACE};
    use super::*;

    fn alloc() -> impl FnMut() -> SurfaceId {
        let mut next = 1u64;
        move || {
            let id = SurfaceId(next);
            next += 1;
            id
        }
    }

    #[test]
    fn remote_tty_targets_parse_and_refuse_unsafe_segments() {
        let t = parse_remote_tty_target("build-01").expect("bare host");
        assert_eq!(
            (t.host.as_str(), t.ns.as_str(), t.term_id.as_deref()),
            ("build-01", DEFAULT_REMOTE_NAMESPACE, None)
        );
        let t = parse_remote_tty_target(" box/rs-wall ").expect("host/ns");
        assert_eq!((t.host.as_str(), t.ns.as_str()), ("box", "rs-wall"));
        let t = parse_remote_tty_target("box/agents/agent-lead").expect("host/ns/id");
        assert_eq!(t.term_id.as_deref(), Some("agent-lead"));
        assert_eq!(t.label(), "box/agents/agent-lead");
        for bad in [
            "",
            "/",
            "box/",
            "/agents",
            "box//x",
            "box/agents/x/y",
            "-oProxyCommand=sh",
            "box/-ns",
            "box/agents/-id",
            "./agents",
            "box/..",
            "box/agents/.",
            "user@box",
            "box/ns;id",
            "box name",
            "box\nname",
        ] {
            assert!(
                parse_remote_tty_target(bad).is_err(),
                "{bad:?} must be refused"
            );
        }
        assert!(parse_remote_tty_target(&"a".repeat(65)).is_err());
    }

    /// Remote terminals never fall back to `ssh` or a local demo: no terminal connection, no
    /// `stream.sock`, or a dial that fails is an error naming what to fix.
    #[test]
    fn remote_tty_fails_loud_without_a_bus_stream() {
        let mut offline = TerminalHub::offline("test-ns");
        let err = spawn_remote_tty(&mut offline, &mut alloc(), "box", None, None, None)
            .err()
            .expect("offline hub");
        assert!(err.contains("offline"), "{err}");
        assert!(
            spawn_remote_tty(&mut offline, &mut alloc(), "-x", None, None, None)
                .err()
                .expect("bad host")
                .contains("host")
        );

        let dir = PathBuf::from(format!("/tmp/ghr-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("mkdir");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o700))
                .expect("chmod 0700");
        }
        let mut hub = TerminalHub::offline_with_wake("test-ns", Arc::new(|| {}));
        let err = spawn_remote_tty(&mut hub, &mut alloc(), "box/agents", None, None, None)
            .err()
            .expect("no stream.sock");
        assert!(err.contains("stream.sock"), "{err}");
        let missing = dir.join("stream.sock");
        let err = spawn_remote_tty(
            &mut hub,
            &mut alloc(),
            "box/agents",
            None,
            None,
            Some(missing.clone()),
        )
        .err()
        .expect("absent stream.sock");
        assert!(
            err.contains("box/agents")
                && err.contains(&missing.display().to_string())
                && !err.contains("unsafe mode"),
            "expected ENOENT dial error (not parent-dir error): {err}"
        );
        let err = spawn_remote_tty(
            &mut hub,
            &mut alloc(),
            "box/agents/agent-lead",
            Some(vec!["htop".to_owned()]),
            None,
            Some(missing),
        )
        .err()
        .expect("attach takes no command");
        assert!(err.contains("no command"), "{err}");
        let _ = std::fs::remove_dir_all(&dir);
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
            while let Ok(p) = read_packet(&mut s) {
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
