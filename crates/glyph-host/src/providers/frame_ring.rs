//! Out-of-process SHM `FrameRing` surfaces: [`FrameRingManager`] hosts
//! `glyph_port::SurfacePortServer`; each connected producer is an [`ExternalRingProvider`].
//!
//! The port server numbers its producers with its own [`SurfaceId`]s; the manager maps each
//! to a host-allocated [`SurfaceId`] so the two id spaces never collide in `WmState`.
//! Replies to a producer collect in the provider's outbox and are flushed through
//! [`FrameRingManager::send`].

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use glyph_port::{
    CompositorMessage, ContentKind, ExternalSurfaceEvent, GpuSurfaceHandle, PixelFrame,
    SurfaceMessage, SurfaceMeta, SurfacePortResponse, SurfacePortServer, SurfaceProvider,
};
use glyph_wm::SurfaceId;

use super::pixels::{validate_frame, AckMode, PixelSurface, MAX_PIXEL_DIM};

/// The SurfacePort socket of the Stage running `group`, inside the user's private `0o700` runtime
/// directory (`<runtime dir>/<APP_NAME>-<group>-surface.sock`, see
/// `glyph_port::frame_ring::private_runtime_dir`). One Stage runs per group, so the name is
/// reused and its lock file with it.
///
/// Fails explicitly if the private runtime directory cannot be verified or created rather than
/// falling back to a shared world-writable `/tmp` path (which `SurfacePortServer::bind` refuses).
pub fn default_surface_socket_path(group: &str) -> Result<PathBuf, String> {
    let file = format!("{}-{group}-surface.sock", crate::APP_NAME);
    glyph_port::frame_ring::private_runtime_dir().map(|dir| dir.join(file))
}

/// The SurfacePort socket to host: the explicit `--stage-surface-socket`, else the default
/// path for `group` under the user's private `0o700` runtime directory.
pub fn resolve_surface_socket(explicit: Option<&Path>, group: &str) -> Result<PathBuf, String> {
    match explicit {
        Some(path) => Ok(path.to_path_buf()),
        None => default_surface_socket_path(group),
    }
}

/// Where one [`ExternalSurfaceEvent`] goes, resolved by [`FrameRingManager::route`].
#[derive(Debug)]
pub enum RingRoute {
    /// A producer connected: create a provider for port surface `port` and open a window.
    New {
        port: SurfaceId,
        meta: SurfaceMeta,
    },
    /// A frame or metadata update for a hosted surface.
    Surface(SurfaceId, ExternalSurfaceEvent),
    /// The producer disconnected.
    Closed(SurfaceId),
    Ignore,
}

/// Hosts the SurfacePort socket and maps port surfaces to host surfaces.
pub struct FrameRingManager {
    server: Option<SurfacePortServer>,
    path: PathBuf,
    port_to_host: HashMap<SurfaceId, SurfaceId>,
}

impl FrameRingManager {
    /// Bind the SurfacePort server at `path`.
    pub fn bind(path: PathBuf, wake: Arc<dyn Fn() + Send + Sync>) -> Result<Self, String> {
        let server = SurfacePortServer::bind(&path, wake)?;
        log::info!(
            "glyph-host: SurfacePort (FrameRing) listening on {}",
            path.display()
        );
        Ok(Self {
            server: Some(server),
            path,
            port_to_host: HashMap::new(),
        })
    }

    #[must_use]
    pub fn socket_path(&self) -> &Path {
        &self.path
    }

    #[must_use]
    pub fn drain_events(&self) -> Vec<ExternalSurfaceEvent> {
        self.server
            .as_ref()
            .map(SurfacePortServer::drain_events)
            .unwrap_or_default()
    }

    /// Send one reply to the producer of port surface `port`.
    pub fn send(&self, port: SurfaceId, msg: SurfacePortResponse) {
        if let Some(server) = &self.server {
            server.send(port, msg);
        }
    }

    /// Forcefully close one producer's connection on the SurfacePort server.
    pub fn disconnect(&self, port: SurfaceId) {
        if let Some(server) = &self.server {
            server.disconnect(port);
        }
    }

    pub fn bind_surface(&mut self, port: SurfaceId, host: SurfaceId) {
        self.port_to_host.insert(port, host);
    }

    pub fn forget(&mut self, host: SurfaceId) {
        self.port_to_host.retain(|_, h| *h != host);
    }

    pub fn route(&mut self, ev: ExternalSurfaceEvent) -> RingRoute {
        match ev {
            ExternalSurfaceEvent::Connected { surface, meta } => {
                if self.port_to_host.contains_key(&surface) {
                    log::warn!(
                        "glyph-host: SurfacePort reconnect for live port {surface:?} ignored"
                    );
                    RingRoute::Ignore
                } else {
                    RingRoute::New {
                        port: surface,
                        meta,
                    }
                }
            }
            ExternalSurfaceEvent::Disconnected { surface } => {
                match self.port_to_host.remove(&surface) {
                    Some(host) => RingRoute::Closed(host),
                    None => RingRoute::Ignore,
                }
            }
            ExternalSurfaceEvent::Frame { surface, .. }
            | ExternalSurfaceEvent::GpuFrame { surface, .. }
            | ExternalSurfaceEvent::MetaUpdated { surface, .. } => {
                match self.port_to_host.get(&surface) {
                    Some(&host) => RingRoute::Surface(host, ev),
                    None => RingRoute::Ignore,
                }
            }
        }
    }
}

impl Drop for FrameRingManager {
    fn drop(&mut self) {
        // Delegate socket unlinking exclusively to `SurfacePortServer::drop`, which verifies
        // the bound `(dev, ino)` inode before removing the path.
        self.server = None;
    }
}

/// One out-of-process producer's surface, uploaded from its SHM ring frames or imported
/// zero-copy from its GPU frames (latest of either kind wins).
pub struct ExternalRingProvider {
    surface_id: SurfaceId,
    port_surface: SurfaceId,
    meta: SurfaceMeta,
    pixels: PixelSurface,
    /// The latest GPU frame not yet taken for import.
    pending_gpu: Option<GpuSurfaceHandle>,
    outbox: Vec<SurfacePortResponse>,
    pending_meta: Option<(Option<String>, Option<bool>)>,
    registered_emitted: bool,
    closed: bool,
    unregister_emitted: bool,
}

impl ExternalRingProvider {
    #[must_use]
    pub fn new(
        surface_id: SurfaceId,
        port_surface: SurfaceId,
        texture_id: u64,
        mut meta: SurfaceMeta,
    ) -> Self {
        meta.kind = ContentKind::ExternalTexture;
        // JSON `1e39` parses to infinity, which the layout state file would save as `null` and
        // then refuse to load.
        if !meta.initial_depth.is_finite() {
            meta.initial_depth = 0.0;
        }
        if meta.title.trim().is_empty() {
            meta.title = format!("surface-port-{}", port_surface.0);
        }
        if meta.app_id.trim().is_empty() {
            meta.app_id = "glyph.surface-port".to_owned();
        }
        Self {
            surface_id,
            port_surface,
            meta,
            pixels: PixelSurface::new(texture_id, AckMode::Explicit),
            pending_gpu: None,
            outbox: Vec::new(),
            pending_meta: None,
            registered_emitted: false,
            closed: false,
            unregister_emitted: false,
        }
    }

    #[must_use]
    pub fn port_surface(&self) -> SurfaceId {
        self.port_surface
    }

    pub fn pixels_mut(&mut self) -> &mut PixelSurface {
        &mut self.pixels
    }

    /// Replies queued for the producer since the last call.
    pub fn take_responses(&mut self) -> Vec<SurfacePortResponse> {
        std::mem::take(&mut self.outbox)
    }

    pub fn mark_closed(&mut self) {
        self.closed = true;
    }

    /// Record that the GPU frame last taken with `take_gpu_surface` was imported
    /// (`StageCompositor::import_gpu_surface` returned `Ok`) and now backs the texture, so
    /// `external_texture()` describes it.
    pub fn mark_gpu_presented(&mut self, width: u32, height: u32, premultiplied: bool) {
        self.pixels.mark_gpu_presented(width, height, premultiplied);
    }

    /// Notify the producer that importing its GPU frame failed cleanly and cancel the pending commit.
    pub fn mark_gpu_import_failed(&mut self, message: String) {
        self.pixels.cancel_pending_commit();
        self.outbox.push(SurfacePortResponse::Error { message });
    }

    /// Apply a routed `Frame` or `MetaUpdated` event.
    pub fn handle_ring_event(&mut self, ev: ExternalSurfaceEvent) {
        match ev {
            ExternalSurfaceEvent::Frame {
                frame,
                ack_configure,
                ..
            } => match validate_frame(&frame) {
                Ok(()) => {
                    // A CPU frame is newer than any GPU frame not yet imported.
                    self.pending_gpu = None;
                    self.pixels.push_frame(frame, ack_configure);
                }
                Err(err) => log::warn!(
                    "glyph-host: SurfacePort {:?} sent an unusable frame: {err}",
                    self.port_surface
                ),
            },
            ExternalSurfaceEvent::GpuFrame {
                handle,
                ack_configure,
                ..
            } => {
                let (w, h) = handle.size_px();
                if w == 0 || h == 0 || w > MAX_PIXEL_DIM || h > MAX_PIXEL_DIM {
                    log::warn!(
                        "glyph-host: SurfacePort {:?} sent an unusable {w}x{h} GPU frame",
                        self.port_surface
                    );
                } else {
                    self.pixels.push_gpu_frame(w, h, ack_configure);
                    self.pending_gpu = Some(handle);
                }
            }
            ExternalSurfaceEvent::MetaUpdated { title, urgent, .. } => {
                if let Some(t) = &title {
                    self.meta.title.clone_from(t);
                }
                self.pending_meta = Some((title, urgent));
            }
            ExternalSurfaceEvent::Disconnected { .. } => self.closed = true,
            ExternalSurfaceEvent::Connected { .. } => {}
        }
    }
}

impl SurfaceProvider for ExternalRingProvider {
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
        if let Some((title, urgent)) = self.pending_meta.take() {
            out.push(SurfaceMessage::UpdateMeta {
                surface: self.surface_id,
                title,
                urgent,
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
                self.outbox
                    .push(SurfacePortResponse::Configure { configure });
            }
            CompositorMessage::Focus { focused, .. } => {
                self.outbox.push(SurfacePortResponse::Focus { focused });
            }
            CompositorMessage::Input { event, .. } => {
                self.outbox.push(SurfacePortResponse::Input { event });
            }
            CompositorMessage::CloseRequested { .. } => {
                self.outbox.push(SurfacePortResponse::CloseRequested);
                self.closed = true;
                self.unregister_emitted = true;
            }
            CompositorMessage::Visibility { .. } => {}
        }
    }

    fn external_texture(&self) -> Option<glyph_port::ExternalTextureDesc> {
        self.pixels.external_texture()
    }

    fn take_pixel_frame(&mut self) -> Option<PixelFrame> {
        self.pixels.take_frame()
    }

    fn take_gpu_surface(&mut self) -> Option<GpuSurfaceHandle> {
        self.pending_gpu.take()
    }
}

#[cfg(test)]
mod tests {
    use glyph_port::{Modifiers, PixelFormat, SurfaceInput};
    use glyph_wm::{ConfigureSerial, WindowConfigure, WindowStateFlags};

    use super::*;

    impl FrameRingManager {
        pub(crate) fn surface_count(&self) -> usize {
            self.port_to_host.len()
        }
    }

    fn ring_frame(w: u32, h: u32) -> PixelFrame {
        PixelFrame {
            width: w,
            height: h,
            stride: w * 4,
            format: PixelFormat::Rgba8,
            premultiplied: false,
            data: vec![7; (w * h * 4) as usize],
        }
    }

    fn provider() -> ExternalRingProvider {
        ExternalRingProvider::new(
            SurfaceId(50),
            SurfaceId(1),
            77,
            SurfaceMeta {
                title: "plasma".to_owned(),
                ..SurfaceMeta::default()
            },
        )
    }

    #[test]
    fn an_overflowing_initial_depth_does_not_reach_the_layout_state() {
        let mut json = serde_json::to_value(SurfaceMeta::default()).unwrap();
        json["initial_depth"] = serde_json::json!(1e39);
        let meta: SurfaceMeta = serde_json::from_value(json).unwrap();
        assert!(meta.initial_depth.is_infinite());
        let p = ExternalRingProvider::new(SurfaceId(50), SurfaceId(1), 77, meta);
        assert_eq!(p.meta().initial_depth, 0.0);
    }

    #[test]
    fn default_socket_path_is_per_group_under_private_runtime_dir() {
        let p = default_surface_socket_path("try").expect("default surface socket path");
        assert!(p
            .to_string_lossy()
            .ends_with("glyph-stage-try-surface.sock"));
        assert_eq!(
            resolve_surface_socket(None, "try").expect("resolve default"),
            p
        );
        assert_eq!(
            resolve_surface_socket(Some(Path::new("/tmp/x.sock")), "try")
                .expect("resolve explicit"),
            PathBuf::from("/tmp/x.sock")
        );
    }

    #[test]
    fn frames_upload_with_producer_acks() {
        let mut p = provider();
        assert!(matches!(p.poll(0.0)[0], SurfaceMessage::Register { .. }));
        p.handle_message(CompositorMessage::Configure {
            surface: SurfaceId(50),
            configure: WindowConfigure {
                serial: ConfigureSerial(4),
                width: 640.0,
                height: 360.0,
                depth: 0.0,
                flags: WindowStateFlags::default(),
            },
        });
        p.handle_ring_event(ExternalSurfaceEvent::Frame {
            surface: SurfaceId(1),
            frame: ring_frame(640, 360),
            serial: 1,
            ack_configure: Some(4),
        });
        let msgs = p.poll(0.0);
        assert!(msgs.iter().any(|m| matches!(
            m,
            SurfaceMessage::Commit {
                ack_configure: Some(ConfigureSerial(4)),
                ..
            }
        )));
        let f = p.take_pixel_frame().expect("frame");
        p.pixels_mut().mark_presented(&f);
        let desc = p.external_texture().expect("desc");
        assert_eq!(
            (desc.texture_id, desc.width, desc.expect_px),
            (77, 640, (640, 360))
        );

        // A malformed frame is dropped, not queued.
        let mut bad = ring_frame(4, 4);
        bad.data.truncate(3);
        p.handle_ring_event(ExternalSurfaceEvent::Frame {
            surface: SurfaceId(1),
            frame: bad,
            serial: 2,
            ack_configure: None,
        });
        assert!(p.take_pixel_frame().is_none());
    }

    fn gpu_event(id: u32, w: u32, h: u32, ack: Option<u64>) -> ExternalSurfaceEvent {
        ExternalSurfaceEvent::GpuFrame {
            surface: SurfaceId(1),
            handle: GpuSurfaceHandle::IoSurface {
                iosurface_id: id,
                width: w,
                height: h,
                format: PixelFormat::Bgra8,
                premultiplied: true,
            },
            serial: u64::from(id),
            ack_configure: ack,
        }
    }

    #[test]
    fn gpu_frames_commit_hand_over_their_handle_and_present() {
        let mut p = provider();
        assert!(matches!(p.poll(0.0)[0], SurfaceMessage::Register { .. }));
        assert!(p.take_gpu_surface().is_none());
        assert!(p.external_texture().is_none());

        // A pending CPU frame is superseded by a newer GPU frame.
        p.handle_ring_event(ExternalSurfaceEvent::Frame {
            surface: SurfaceId(1),
            frame: ring_frame(8, 8),
            serial: 1,
            ack_configure: None,
        });
        p.handle_ring_event(gpu_event(21, 320, 200, Some(6)));
        let msgs = p.poll(0.0);
        assert!(
            msgs.iter().any(|m| matches!(
                m,
                SurfaceMessage::Commit {
                    ack_configure: Some(ConfigureSerial(6)),
                    committed_size,
                    ..
                } if *committed_size == (320.0, 200.0)
            )),
            "{msgs:?}"
        );
        assert!(p.take_pixel_frame().is_none(), "CPU frame superseded");
        let handle = p.take_gpu_surface().expect("GPU handle handed over");
        assert!(matches!(
            handle,
            GpuSurfaceHandle::IoSurface {
                iosurface_id: 21,
                ..
            }
        ));
        assert!(p.take_gpu_surface().is_none(), "taken once");
        // Nothing is described until the import is reported.
        assert!(p.external_texture().is_none());
        p.mark_gpu_presented(320, 200, true);
        let desc = p.external_texture().expect("desc after import");
        assert_eq!(
            (desc.texture_id, desc.width, desc.height, desc.premultiplied),
            (77, 320, 200, true)
        );

        // Latest wins between two untaken GPU frames; a CPU frame then supersedes both.
        p.handle_ring_event(gpu_event(22, 64, 64, None));
        p.handle_ring_event(gpu_event(23, 64, 64, None));
        assert!(matches!(
            p.take_gpu_surface(),
            Some(GpuSurfaceHandle::IoSurface {
                iosurface_id: 23,
                ..
            })
        ));
        p.handle_ring_event(gpu_event(24, 64, 64, None));
        p.handle_ring_event(ExternalSurfaceEvent::Frame {
            surface: SurfaceId(1),
            frame: ring_frame(8, 8),
            serial: 2,
            ack_configure: None,
        });
        assert!(p.take_gpu_surface().is_none(), "CPU frame supersedes");
        assert!(p.take_pixel_frame().is_some());

        // An unusable GPU frame is dropped without a commit.
        let _ = p.poll(0.0);
        p.handle_ring_event(gpu_event(25, 0, 64, None));
        p.handle_ring_event(gpu_event(26, MAX_PIXEL_DIM + 1, 64, None));
        assert!(p.take_gpu_surface().is_none());
        assert!(!p
            .poll(0.0)
            .iter()
            .any(|m| matches!(m, SurfaceMessage::Commit { .. })));
    }

    struct PrivateTestDir(PathBuf);

    impl PrivateTestDir {
        fn new(label: &str) -> Self {
            use std::os::unix::fs::PermissionsExt;
            let path = PathBuf::from(format!("/tmp/ghfr-{label}-{}", std::process::id()));
            let _ = std::fs::remove_dir_all(&path);
            std::fs::create_dir_all(&path).expect("mkdir");
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o700))
                .expect("chmod 0700");
            Self(path)
        }

        fn join(&self, name: &str) -> PathBuf {
            self.0.join(name)
        }
    }

    impl Drop for PrivateTestDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn manager_routes_gpu_frames_to_bound_surfaces_only() {
        let dir = PrivateTestDir::new("gpu");
        let sock = dir.join("s.sock");
        let mut m = FrameRingManager::bind(sock, Arc::new(|| {})).expect("bind");
        assert!(matches!(
            m.route(gpu_event(1, 8, 8, None)),
            RingRoute::Ignore
        ));
        m.bind_surface(SurfaceId(1), SurfaceId(50));
        match m.route(gpu_event(2, 8, 8, None)) {
            RingRoute::Surface(host, ExternalSurfaceEvent::GpuFrame { .. }) => {
                assert_eq!(host, SurfaceId(50));
            }
            other => panic!("expected GpuFrame route, got {other:?}"),
        }
    }

    #[test]
    fn compositor_messages_forward_to_producer() {
        let mut p = provider();
        let configure = WindowConfigure {
            serial: ConfigureSerial(9),
            width: 100.0,
            height: 50.0,
            depth: 0.0,
            flags: WindowStateFlags::default(),
        };
        p.handle_message(CompositorMessage::Configure {
            surface: SurfaceId(50),
            configure,
        });
        p.handle_message(CompositorMessage::Focus {
            surface: SurfaceId(50),
            focused: true,
        });
        let key = SurfaceInput::Key {
            key: "a".to_owned(),
            code: Some("KeyA".to_owned()),
            text: Some("a".to_owned()),
            pressed: true,
            repeat: false,
            mods: Modifiers::default(),
        };
        p.handle_message(CompositorMessage::Input {
            surface: SurfaceId(50),
            event: key.clone(),
        });
        p.handle_message(CompositorMessage::CloseRequested {
            surface: SurfaceId(50),
        });
        assert_eq!(
            p.take_responses(),
            vec![
                SurfacePortResponse::Configure { configure },
                SurfacePortResponse::Focus { focused: true },
                SurfacePortResponse::Input { event: key },
                SurfacePortResponse::CloseRequested,
            ]
        );
        // Closed by the compositor: no Unregister echo, nothing more forwarded.
        assert!(!p
            .poll(0.0)
            .iter()
            .any(|m| matches!(m, SurfaceMessage::Unregister { .. })));
        p.handle_message(CompositorMessage::Focus {
            surface: SurfaceId(50),
            focused: false,
        });
        assert!(p.take_responses().is_empty());
    }

    #[test]
    fn manager_maps_port_ids_and_cleans_socket_on_drop() {
        let dir = PrivateTestDir::new("map");
        let path = dir.join("s.sock");
        let mut m = FrameRingManager::bind(path.clone(), Arc::new(|| {})).expect("bind");
        assert_eq!(m.socket_path(), path.as_path());
        assert!(matches!(
            m.route(ExternalSurfaceEvent::Connected {
                surface: SurfaceId(1),
                meta: SurfaceMeta::default(),
            }),
            RingRoute::New {
                port: SurfaceId(1),
                ..
            }
        ));
        m.bind_surface(SurfaceId(1), SurfaceId(50));
        assert!(matches!(
            m.route(ExternalSurfaceEvent::MetaUpdated {
                surface: SurfaceId(1),
                title: Some("x".to_owned()),
                urgent: None,
            }),
            RingRoute::Surface(SurfaceId(50), _)
        ));
        assert!(matches!(
            m.route(ExternalSurfaceEvent::Disconnected {
                surface: SurfaceId(1),
            }),
            RingRoute::Closed(SurfaceId(50))
        ));
        assert_eq!(m.surface_count(), 0);

        // Dropping the manager drops `SurfacePortServer`, which removes its bound socket inode.
        drop(m);
        assert!(!path.exists());
    }

    #[test]
    fn manager_drop_does_not_unlink_replaced_socket_path() {
        let dir = PrivateTestDir::new("ino");
        let path = dir.join("s.sock");
        let m = FrameRingManager::bind(path.clone(), Arc::new(|| {})).expect("bind");
        // Replace the path with a different file/inode before dropping `m`.
        std::fs::remove_file(&path).expect("rm");
        std::fs::write(&path, b"other-owner").expect("write replacement");
        drop(m);
        assert_eq!(
            std::fs::read(&path).expect("replacement must remain intact"),
            b"other-owner"
        );
    }
}
