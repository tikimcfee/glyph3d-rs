//! Versioned SurfacePort handshake and [`SurfaceProvider`] trait.

use std::sync::Arc;

use glyph_wm::{ConfigureSerial, SizeConstraints, SurfaceId, WindowConfigure};
use serde::{Deserialize, Serialize};
use term_cells::Screen;

/// SurfacePort wire & contract version.
pub const PROTOCOL_VERSION: u32 = 1;

/// High-level content family a surface produces.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum ContentKind {
    /// Character cell grid rendered by the compositor's native Slug cell pipeline.
    CellGrid,
    /// Native 3D scene rendered into a dedicated GPU render target or shared scene pass.
    Scene3D,
    /// Native `glyph-ui` draw tree (bars, palettes, inspectors).
    UiTree,
    /// External GPU texture / frame ring / Wayland / video stream.
    ExternalTexture,
}

/// Static + mutable metadata announced when a surface registers.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct SurfaceMeta {
    pub title: String,
    pub app_id: String,
    pub kind: ContentKind,
    pub constraints: SizeConstraints,
    /// Preferred 3D slab depth (`0.0` for flat 2D surfaces, `> 0.0` for 3D volumes).
    pub initial_depth: f32,
    /// False for non-focus-stealing popups/previews.
    pub takes_key_focus: bool,
}

impl Default for SurfaceMeta {
    fn default() -> Self {
        Self {
            title: String::new(),
            app_id: String::new(),
            kind: ContentKind::ExternalTexture,
            constraints: SizeConstraints::default(),
            initial_depth: 0.0,
            takes_key_focus: true,
        }
    }
}

/// Keyboard modifier mask passed across the SurfacePort boundary.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Modifiers {
    pub shift: bool,
    pub ctrl: bool,
    pub alt: bool,
    pub super_key: bool,
}

/// Pointer button identifier passed across the SurfacePort boundary.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum MouseButton {
    Left,
    Right,
    Middle,
    Other(u16),
}

/// Generic input event routed from the compositor to a surface provider.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub enum SurfaceInput {
    Key {
        key: String,
        text: Option<String>,
        pressed: bool,
        mods: Modifiers,
    },
    PointerMotion {
        x: f32,
        y: f32,
    },
    PointerLeave,
    PointerButton {
        button: MouseButton,
        pressed: bool,
        x: f32,
        y: f32,
    },
    Scroll {
        dx: f32,
        dy: f32,
        x: f32,
        y: f32,
    },
    Paste(String),
}

/// Messages sent from a surface provider to the compositor.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub enum SurfaceMessage {
    Register {
        surface: SurfaceId,
        meta: SurfaceMeta,
    },
    Commit {
        surface: SurfaceId,
        serial: u64,
        ack_configure: Option<ConfigureSerial>,
        committed_size: (f32, f32),
        content_gen: u64,
    },
    UpdateMeta {
        surface: SurfaceId,
        title: Option<String>,
        urgent: Option<bool>,
        constraints: Option<SizeConstraints>,
    },
    RequestFocus {
        surface: SurfaceId,
    },
    Unregister {
        surface: SurfaceId,
    },
}

/// Messages sent from the compositor to a surface provider.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub enum CompositorMessage {
    Configure {
        surface: SurfaceId,
        configure: WindowConfigure,
    },
    Visibility {
        surface: SurfaceId,
        visible: bool,
    },
    Focus {
        surface: SurfaceId,
        focused: bool,
    },
    Input {
        surface: SurfaceId,
        event: SurfaceInput,
    },
    CloseRequested {
        surface: SurfaceId,
    },
}

/// Descriptor for a registered GPU texture presented by a surface provider.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ExternalTextureDesc {
    /// Opaque texture handle registered with `glyph-compose`.
    pub texture_id: u64,
    /// Current backing texture dimensions in physical pixels.
    pub width: u32,
    pub height: u32,
    /// Expected logical/physical size for `expect_px` top-left resize anchoring.
    pub expect_px: (u32, u32),
    pub premultiplied: bool,
}

/// Trait implemented by every surface source (terminals, 3D Repo scenes, future Wayland /
/// `frame_ring` / remote TTY / `rex` providers).
pub trait SurfaceProvider: Send {
    fn surface_id(&self) -> SurfaceId;
    fn meta(&self) -> &SurfaceMeta;
    /// Advance provider state by `dt_secs` and emit any pending [`SurfaceMessage`]s.
    fn poll(&mut self, dt_secs: f32) -> Vec<SurfaceMessage>;
    /// Handle one message sent by the compositor (`Configure`, `Input`, `Focus`, etc.).
    fn handle_message(&mut self, msg: CompositorMessage);
    /// Return the latest immutable terminal screen snapshot if this is a [`ContentKind::CellGrid`] surface.
    fn cell_screen(&self) -> Option<Arc<Screen>> {
        None
    }
    /// Return the latest GPU texture descriptor if this surface renders into a GPU texture.
    fn external_texture(&self) -> Option<ExternalTextureDesc> {
        None
    }
}
