//! Surface providers bridging external content sources into `glyph-port`.

pub mod frame_ring;
pub mod pixels;
pub mod remote;
pub mod repo_scene;
pub mod terminal;
pub mod wayland;

pub use frame_ring::{ExternalRingProvider, FrameRingManager};
pub use pixels::PixelSurface;
pub use remote::{spawn_remote_tty, RemoteStreamProvider};
pub use repo_scene::{Scene3DProvider, DEFAULT_SCENE_DEPTH};
pub use terminal::{TerminalHub, TerminalProvider, DEFAULT_CELL_SIZE};
pub use wayland::{spawn_wayland_app, w3c_code_to_evdev, WaylandManager, WaylandSurfaceProvider};

use glyph_compose::StageCompositor;
use glyph_gpu::gpu::GpuContext;
use glyph_port::{PixelFrame, SurfaceProvider};

/// Concrete host provider slot managed by [`crate::app::StageApp`].
pub enum HostProvider {
    Terminal(Box<TerminalProvider>),
    Scene3D(Box<Scene3DProvider>),
    Wayland(Box<WaylandSurfaceProvider>),
    ExternalRing(Box<ExternalRingProvider>),
    RemoteStream(Box<RemoteStreamProvider>),
}

/// Per-kind provider counts (`ListPorts`).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, serde::Serialize)]
pub struct ProviderCounts {
    pub terminal: usize,
    pub scene3d: usize,
    pub wayland: usize,
    pub external_ring: usize,
    pub remote_stream: usize,
}

impl ProviderCounts {
    pub fn count<'a>(providers: impl IntoIterator<Item = &'a HostProvider>) -> Self {
        let mut c = Self::default();
        for p in providers {
            match p {
                HostProvider::Terminal(_) => c.terminal += 1,
                HostProvider::Scene3D(_) => c.scene3d += 1,
                HostProvider::Wayland(_) => c.wayland += 1,
                HostProvider::ExternalRing(_) => c.external_ring += 1,
                HostProvider::RemoteStream(_) => c.remote_stream += 1,
            }
        }
        c
    }
}

impl HostProvider {
    #[must_use]
    pub fn as_provider(&self) -> &dyn SurfaceProvider {
        match self {
            Self::Terminal(t) => t.as_ref(),
            Self::Scene3D(s) => s.as_ref(),
            Self::Wayland(w) => w.as_ref(),
            Self::ExternalRing(r) => r.as_ref(),
            Self::RemoteStream(r) => r.as_ref(),
        }
    }

    pub fn as_provider_mut(&mut self) -> &mut dyn SurfaceProvider {
        match self {
            Self::Terminal(t) => t.as_mut(),
            Self::Scene3D(s) => s.as_mut(),
            Self::Wayland(w) => w.as_mut(),
            Self::ExternalRing(r) => r.as_mut(),
            Self::RemoteStream(r) => r.as_mut(),
        }
    }

    /// The CPU pixel state of a pixel-uploading provider.
    pub fn pixel_surface_mut(&mut self) -> Option<&mut PixelSurface> {
        match self {
            Self::Wayland(w) => Some(w.pixels_mut()),
            Self::ExternalRing(r) => Some(r.pixels_mut()),
            Self::RemoteStream(r) => Some(r.pixels_mut()),
            Self::Terminal(_) | Self::Scene3D(_) => None,
        }
    }

    /// Upload this provider's pending [`PixelFrame`] through `upload(texture_id, frame)`,
    /// recording it as presented when the upload succeeds. Returns `true` on upload.
    pub fn upload_pixels_with(&mut self, upload: &mut dyn FnMut(u64, &PixelFrame) -> bool) -> bool {
        let Some(frame) = self.as_provider_mut().take_pixel_frame() else {
            return false;
        };
        let Some(px) = self.pixel_surface_mut() else {
            return false;
        };
        let texture_id = px.texture_id();
        if upload(texture_id, &frame) {
            px.mark_presented(&frame);
            true
        } else {
            log::debug!(
                "glyph-host: upload of {}x{} frame to texture {texture_id} refused",
                frame.width,
                frame.height
            );
            false
        }
    }

    /// Upload any pending pixel frame via `StageCompositor::upload_pixel_frame`.
    pub fn upload_pixels(&mut self, gpu: &GpuContext, compositor: &mut StageCompositor) -> bool {
        self.upload_pixels_with(&mut |id, frame| compositor.upload_pixel_frame(gpu, id, frame))
    }

    /// Send queued commands to the nested Wayland server or SurfacePort producer.
    pub fn flush_outbox(&mut self, wayland: &WaylandManager, ring: Option<&FrameRingManager>) {
        match self {
            Self::Wayland(w) => {
                for cmd in w.take_commands() {
                    wayland.send(cmd);
                }
            }
            Self::ExternalRing(r) => {
                let port = r.port_surface();
                let responses = r.take_responses();
                if let Some(ring) = ring {
                    for msg in responses {
                        ring.send(port, msg);
                    }
                }
            }
            Self::Terminal(_) | Self::Scene3D(_) | Self::RemoteStream(_) => {}
        }
    }

    /// Render any offscreen GPU scene targets and register updated views with `compositor`.
    /// Returns `true` if a new offscreen frame was rendered.
    pub fn render_offscreen(
        &mut self,
        gpu: &GpuContext,
        compositor: &mut StageCompositor,
        elapsed_secs: f32,
    ) -> bool {
        match self {
            Self::Scene3D(s) => s.render_if_needed(gpu, compositor, elapsed_secs),
            _ => false,
        }
    }

    /// Unregister any GPU texture owned by this provider from `compositor`.
    pub fn unregister_gpu(&mut self, compositor: &mut StageCompositor) {
        if let Self::Scene3D(s) = self {
            s.unregister_texture(compositor);
        } else if let Some(px) = self.pixel_surface_mut() {
            compositor.unregister_texture(px.texture_id());
        }
    }

    /// Cell metrics if this provider is a terminal grid surface.
    #[must_use]
    pub fn cell_size(&self) -> Option<(f32, f32)> {
        match self {
            Self::Terminal(t) => Some(t.cell_size()),
            _ => None,
        }
    }

    /// Whether this provider is actively animating and requires another frame tick.
    #[must_use]
    pub fn is_animating(&self) -> bool {
        match self {
            Self::Scene3D(s) => s.is_animating(),
            _ => false,
        }
    }

    /// Update the display DPI scale factor for offscreen GPU render targets.
    pub fn set_scale_factor(&mut self, scale_factor: f32) {
        if let Self::Scene3D(s) = self {
            s.set_scale_factor(scale_factor);
        }
    }
}

#[cfg(test)]
mod tests {
    use std::time::Instant;

    use glyph_port::{CompositorMessage, ExternalSurfaceEvent, PixelFormat, SurfaceMeta};
    use glyph_wayland::{ClientId, ShmFormat, ShmFrame, SurfaceKey, WaylandEvent};
    use glyph_wm::SurfaceId;

    use super::*;

    #[test]
    fn upload_pixels_marks_presented_only_on_success() {
        let key = SurfaceKey {
            client: ClientId(2),
            object_id: 9,
        };
        let mut slot = HostProvider::Wayland(Box::new(WaylandSurfaceProvider::new(
            SurfaceId(5),
            key,
            55,
            "mpv".to_owned(),
            String::new(),
            Instant::now(),
        )));
        let mut uploads = Vec::new();
        // Nothing pending: no upload attempted.
        assert!(!slot.upload_pixels_with(&mut |id, f| {
            uploads.push((id, f.width));
            true
        }));
        assert!(uploads.is_empty());

        let commit = |slot: &mut HostProvider| {
            if let HostProvider::Wayland(w) = slot {
                w.handle_wayland_event(WaylandEvent::CommitShm {
                    surface: key,
                    frame: ShmFrame {
                        width: 4,
                        height: 2,
                        stride: 16,
                        format: ShmFormat::Xrgb8888,
                        data: vec![0; 32],
                    },
                });
            }
        };
        commit(&mut slot);
        // A refused upload leaves no texture descriptor.
        assert!(!slot.upload_pixels_with(&mut |_, _| false));
        assert!(slot.as_provider().external_texture().is_none());

        commit(&mut slot);
        assert!(slot.upload_pixels_with(&mut |id, f| {
            uploads.push((id, f.width));
            true
        }));
        assert_eq!(uploads, vec![(55, 4)]);
        let desc = slot.as_provider().external_texture().expect("presented");
        assert_eq!((desc.width, desc.height, desc.premultiplied), (4, 2, false));
    }

    #[test]
    fn external_ring_upload_and_counts() {
        let mut ring =
            ExternalRingProvider::new(SurfaceId(6), SurfaceId(1), 66, SurfaceMeta::default());
        ring.handle_ring_event(ExternalSurfaceEvent::Frame {
            surface: SurfaceId(1),
            frame: PixelFrame {
                width: 2,
                height: 2,
                stride: 8,
                format: PixelFormat::Rgba8,
                premultiplied: false,
                data: vec![0; 16],
            },
            serial: 1,
            ack_configure: None,
        });
        let mut slot = HostProvider::ExternalRing(Box::new(ring));
        let mut seen = None;
        assert!(slot.upload_pixels_with(&mut |id, _| {
            seen = Some(id);
            true
        }));
        assert_eq!(seen, Some(66));
        assert!(slot.cell_size().is_none());

        // Wayland outbox flushes through a disabled manager without panicking.
        let mut wl = HostProvider::Wayland(Box::new(WaylandSurfaceProvider::new(
            SurfaceId(7),
            SurfaceKey {
                client: ClientId(1),
                object_id: 1,
            },
            77,
            String::new(),
            String::new(),
            Instant::now(),
        )));
        wl.as_provider_mut()
            .handle_message(CompositorMessage::Focus {
                surface: SurfaceId(7),
                focused: true,
            });
        wl.flush_outbox(&WaylandManager::disabled(), None);
        if let HostProvider::Wayland(w) = &mut wl {
            assert!(w.take_commands().is_empty());
        }

        let counts = ProviderCounts::count([&slot, &wl]);
        assert_eq!(counts.external_ring, 1);
        assert_eq!(counts.wayland, 1);
        assert_eq!(counts.terminal, 0);
    }
}
