//! Remote pixel streams: opening a `RemoteStreamProvider` window.

use glyph_wm::{SurfaceId, WindowId};

use super::StageApp;
use crate::providers::{HostProvider, RemoteStreamProvider};

impl StageApp {
    pub(super) fn connect_remote_stream(
        &mut self,
        addr: &str,
        title: Option<String>,
    ) -> Result<(WindowId, SurfaceId), String> {
        let sid = self.alloc_surface_id();
        let tex_id = self.alloc_texture_id();
        let provider =
            RemoteStreamProvider::connect(sid, tex_id, addr, title, self.make_wake_fn())?;
        self.register_provider_window(HostProvider::RemoteStream(Box::new(provider)), None)
            .ok_or_else(|| "no active workspace available to host remote stream".to_owned())
    }
}
