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

/// Pixel buffer format for CPU/SHM/remote surface uploads.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PixelFormat {
    /// 8-bit sRGB RGBA (`[R, G, B, A]`).
    Rgba8,
    /// 8-bit sRGB BGRA (`[B, G, R, A]`, matches Wayland `WL_SHM_FORMAT_ARGB8888` on LE).
    Bgra8,
    /// 8-bit sRGB BGRX (`[B, G, R, X]`, matches Wayland `WL_SHM_FORMAT_XRGB8888`, opaque alpha).
    Xrgb8,
}

/// Color space of uploaded CPU/SHM/remote pixel buffers.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ColorSpace {
    /// Standard sRGB (Phase 2c baseline).
    #[default]
    Srgb,
    /// Display P3 (reserved for wide-gamut remote surfaces).
    DisplayP3,
    /// BT.709 limited range (reserved).
    Bt709Limited,
    /// BT.709 full range (reserved).
    Bt709Full,
}

/// CPU-accessible pixel frame handed across `SurfaceProvider::take_pixel_frame` for GPU upload.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PixelFrame {
    pub width: u32,
    pub height: u32,
    /// Bytes per row (`>= width * 4`).
    pub stride: u32,
    pub format: PixelFormat,
    /// Whether RGB channels are already premultiplied by alpha.
    pub premultiplied: bool,
    pub data: Vec<u8>,
}

impl PixelFrame {
    /// Validate this frame's dimensions, stride, and byte length against `max_dim` without
    /// arithmetic overflow.
    pub fn validate(&self, max_dim: u32) -> Result<(), String> {
        if self.width == 0 || self.height == 0 {
            return Err(format!("empty frame {}x{}", self.width, self.height));
        }
        if self.width > max_dim || self.height > max_dim {
            return Err(format!(
                "frame {}x{} exceeds {max_dim}px limit",
                self.width, self.height
            ));
        }
        let min_stride = u64::from(self.width) * 4;
        if u64::from(self.stride) < min_stride {
            return Err(format!(
                "stride {} below width*4 = {min_stride}",
                self.stride
            ));
        }
        // `u32::MAX * u32::MAX < u64::MAX`, so widening to `u64` cannot overflow.
        let needed = u64::from(self.stride) * u64::from(self.height);
        if (self.data.len() as u64) < needed {
            return Err(format!(
                "frame data {} bytes, needs {needed}",
                self.data.len()
            ));
        }
        Ok(())
    }
}

/// One dirty rectangle update inside an atomic [`PixelBatch`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PixelRectUpdate {
    /// Physical x origin (`x + width <= batch.width`).
    pub x: u32,
    /// Physical y origin (`y + height <= batch.height`).
    pub y: u32,
    /// Rectangle width in physical pixels (`>= 1`).
    pub width: u32,
    /// Rectangle height in physical pixels (`>= 1`).
    pub height: u32,
    /// Bytes per row (`>= width * 4`).
    pub stride: u32,
    pub data: Vec<u8>,
}

/// Atomic multi-rectangle pixel update batch handed across [`SurfaceProvider::take_pixel_batches`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PixelBatch {
    /// Strictly monotonic per-stream batch sequence number (`1, 2, 3, ...`).
    pub batch_seq: u32,
    /// Surface generation incremented by the sender on every resize, format, or scale change.
    pub surface_gen: u32,
    /// Target surface layer (`0` = main pane, non-zero = overlay id).
    pub layer: u32,
    /// Backing texture width in physical pixels.
    pub width: u32,
    /// Backing texture height in physical pixels.
    pub height: u32,
    /// HiDPI buffer scale in 8.8 fixed point (`256 = 1.0x`, `512 = 2.0x`).
    pub scale_fp8: u16,
    pub format: PixelFormat,
    pub color_space: ColorSpace,
    /// Whether RGB channels are already premultiplied by alpha.
    pub premultiplied: bool,
    /// `true` when this batch replaces the full surface (may reallocate / resize texture);
    /// `false` for a partial dirty-rect patch against an existing matching backing texture.
    pub full_frame: bool,
    /// Optional compositor configure serial applied by this batch.
    pub ack_configure: Option<u64>,
    /// Non-empty list of decoded pixel rectangles in physical coordinates.
    pub rects: Vec<PixelRectUpdate>,
}

impl PixelBatch {
    /// Validate this batch's dimensions, scale, color space, every rect's bounds/stride/byte
    /// length (overflow-safe), and full-surface coverage when `full_frame` is `true` without
    /// allocating an intermediate rect-bounds `Vec`.
    pub fn validate(&self, max_dim: u32) -> Result<(), String> {
        if self.width == 0 || self.height == 0 {
            return Err(format!("empty batch {}x{}", self.width, self.height));
        }
        if self.width > max_dim || self.height > max_dim {
            return Err(format!(
                "batch {}x{} exceeds {max_dim}px limit",
                self.width, self.height
            ));
        }
        if self.scale_fp8 == 0 {
            return Err("batch scale_fp8 must be non-zero".to_owned());
        }
        if self.color_space != ColorSpace::Srgb {
            return Err(format!(
                "unsupported batch color space {:?}",
                self.color_space
            ));
        }
        if self.rects.is_empty() {
            return Err("batch has zero rects".to_owned());
        }
        for (idx, rect) in self.rects.iter().enumerate() {
            if rect.width == 0 || rect.height == 0 {
                return Err(format!(
                    "batch rect[{idx}] is empty {}x{}",
                    rect.width, rect.height
                ));
            }
            let end_x = u64::from(rect.x) + u64::from(rect.width);
            let end_y = u64::from(rect.y) + u64::from(rect.height);
            if end_x > u64::from(self.width) || end_y > u64::from(self.height) {
                return Err(format!(
                    "batch rect[{idx}] ({},{} {}x{}) exceeds {}x{}",
                    rect.x, rect.y, rect.width, rect.height, self.width, self.height
                ));
            }
            let min_stride = u64::from(rect.width) * 4;
            if u64::from(rect.stride) < min_stride {
                return Err(format!(
                    "batch rect[{idx}] stride {} below width*4 = {min_stride}",
                    rect.stride
                ));
            }
            // `u32::MAX * u32::MAX < u64::MAX`, so widening to `u64` cannot overflow.
            let needed = u64::from(rect.stride) * u64::from(rect.height);
            if (rect.data.len() as u64) < needed {
                return Err(format!(
                    "batch rect[{idx}] data {} bytes, needs {needed}",
                    rect.data.len()
                ));
            }
        }
        if self.full_frame
            && !crate::remote::full_frame_rects_cover_surface(
                self.width,
                self.height,
                &self.rects,
                |r| (r.x, r.y, r.width, r.height),
            )
        {
            return Err(format!(
                "FULL_FRAME batch rects do not cover full surface {}x{}",
                self.width, self.height
            ));
        }
        Ok(())
    }
}

/// Generic input event routed from the compositor to a surface provider.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub enum SurfaceInput {
    Key {
        /// Logical key name (W3C `KeyboardEvent.key`, e.g. `"a"`, `"Enter"`, `"["`).
        key: String,
        /// Optional physical key code (W3C `KeyboardEvent.code`, e.g. `"KeyA"`, `"BracketLeft"`).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        code: Option<String>,
        text: Option<String>,
        pressed: bool,
        #[serde(default)]
        repeat: bool,
        mods: Modifiers,
    },
    PointerMotion {
        x: f32,
        y: f32,
        #[serde(default)]
        mods: Modifiers,
    },
    PointerLeave,
    PointerButton {
        button: MouseButton,
        pressed: bool,
        x: f32,
        y: f32,
        #[serde(default)]
        mods: Modifiers,
    },
    Scroll {
        dx: f32,
        dy: f32,
        x: f32,
        y: f32,
        #[serde(default)]
        mods: Modifiers,
    },
    Paste(String),
    /// Active OS IME composition text (uncommitted preedit). `cursor` holds UTF-8 byte offsets
    /// `(start, end)` within `text`; empty `text` with `cursor: None` clears active preedit.
    ImePreedit {
        text: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        cursor: Option<(u32, u32)>,
    },
    /// Committed OS IME string (distinct from clipboard [`Self::Paste`]).
    ImeCommit {
        text: String,
    },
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
        #[serde(default, skip_serializing_if = "Option::is_none")]
        app_id: Option<String>,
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
    /// Optional buffer-pixel source crop `[x, y, width, height]` for [`Self::external_texture`]
    /// (e.g. `wp_viewport.set_source` or CSD crop); `None` samples the full texture.
    fn texture_src_rect(&self) -> Option<[f32; 4]> {
        None
    }
    /// Take the latest pending CPU/SHM pixel frame for upload into `StageCompositor`.
    fn take_pixel_frame(&mut self) -> Option<PixelFrame> {
        None
    }
    /// Take all pending atomic CPU pixel batches in FIFO order for upload into `StageCompositor`.
    fn take_pixel_batches(&mut self) -> Vec<PixelBatch> {
        Vec::new()
    }
    /// Hint the provider's target presentation cadence in Hz (`1..=1000`).
    fn set_target_pace_hz(&mut self, _hz: u16) {}
    /// Notify the provider of its hosting output's display DPI scale factor (e.g. `1.0`, `2.0`).
    fn set_scale_factor(&mut self, _scale: f32) {}
    /// Take the latest pending zero-copy GPU surface handle (Linux DMA-BUF or macOS IOSurface).
    fn take_gpu_surface(&mut self) -> Option<crate::gpu_handle::GpuSurfaceHandle> {
        None
    }
}

#[cfg(test)]
mod tests {
    use glyph_wm::{
        ConfigureSerial, SizeConstraints, SurfaceId, WindowConfigure, WindowStateFlags,
    };

    use super::*;

    fn assert_send<T: Send>() {}

    #[test]
    fn protocol_version_and_defaults() {
        assert_eq!(PROTOCOL_VERSION, 1);
        let meta = SurfaceMeta::default();
        assert_eq!(meta.kind, ContentKind::ExternalTexture);
        assert_eq!(meta.initial_depth, 0.0);
        assert!(meta.takes_key_focus);
        assert!(meta.title.is_empty());

        let mods = Modifiers::default();
        assert!(!mods.shift && !mods.ctrl && !mods.alt && !mods.super_key);
    }

    #[test]
    fn surface_message_all_variants_roundtrip() {
        let messages = vec![
            SurfaceMessage::Register {
                surface: SurfaceId(10),
                meta: SurfaceMeta {
                    title: "bash".to_owned(),
                    app_id: "glyph.terminal".to_owned(),
                    kind: ContentKind::CellGrid,
                    constraints: SizeConstraints {
                        min_width: 180.0,
                        min_height: 108.0,
                        max_width: Some(3840.0),
                        max_height: Some(2160.0),
                        step_x: Some(9.0),
                        step_y: Some(18.0),
                        aspect_ratio: None,
                    },
                    initial_depth: 0.0,
                    takes_key_focus: true,
                },
            },
            SurfaceMessage::Commit {
                surface: SurfaceId(10),
                serial: 5,
                ack_configure: Some(ConfigureSerial(3)),
                committed_size: (720.0, 432.0),
                content_gen: 12,
            },
            SurfaceMessage::Commit {
                surface: SurfaceId(11),
                serial: 6,
                ack_configure: None,
                committed_size: (800.0, 600.0),
                content_gen: 1,
            },
            SurfaceMessage::UpdateMeta {
                surface: SurfaceId(10),
                title: Some("vim Cargo.toml".to_owned()),
                app_id: Some("glyph.terminal".to_owned()),
                urgent: Some(true),
                constraints: None,
            },
            SurfaceMessage::RequestFocus {
                surface: SurfaceId(10),
            },
            SurfaceMessage::Unregister {
                surface: SurfaceId(10),
            },
        ];

        for msg in messages {
            let json = serde_json::to_string(&msg).expect("serialize SurfaceMessage");
            let parsed: SurfaceMessage =
                serde_json::from_str(&json).expect("deserialize SurfaceMessage");
            assert_eq!(parsed, msg);
        }
    }

    #[test]
    fn compositor_message_and_surface_input_all_variants_roundtrip() {
        let inputs = vec![
            SurfaceInput::Key {
                key: "KeyA".to_owned(),
                code: Some("KeyA".to_owned()),
                text: Some("a".to_owned()),
                pressed: true,
                repeat: true,
                mods: Modifiers {
                    shift: false,
                    ctrl: true,
                    alt: false,
                    super_key: false,
                },
            },
            SurfaceInput::PointerMotion {
                x: 123.5,
                y: 45.25,
                mods: Modifiers {
                    shift: true,
                    ctrl: false,
                    alt: false,
                    super_key: false,
                },
            },
            SurfaceInput::PointerLeave,
            SurfaceInput::PointerButton {
                button: MouseButton::Left,
                pressed: true,
                x: 10.0,
                y: 20.0,
                mods: Modifiers::default(),
            },
            SurfaceInput::PointerButton {
                button: MouseButton::Right,
                pressed: false,
                x: 10.0,
                y: 20.0,
                mods: Modifiers::default(),
            },
            SurfaceInput::PointerButton {
                button: MouseButton::Middle,
                pressed: true,
                x: 10.0,
                y: 20.0,
                mods: Modifiers::default(),
            },
            SurfaceInput::PointerButton {
                button: MouseButton::Other(4),
                pressed: true,
                x: 10.0,
                y: 20.0,
                mods: Modifiers::default(),
            },
            SurfaceInput::Scroll {
                dx: 0.0,
                dy: -3.0,
                x: 50.0,
                y: 60.0,
                mods: Modifiers::default(),
            },
            SurfaceInput::Paste("hello\nworld".to_owned()),
            SurfaceInput::ImePreedit {
                text: "nihao".to_owned(),
                cursor: Some((0, 5)),
            },
            SurfaceInput::ImePreedit {
                text: String::new(),
                cursor: None,
            },
            SurfaceInput::ImeCommit {
                text: "你好".to_owned(),
            },
        ];

        let mut msgs = vec![
            CompositorMessage::Configure {
                surface: SurfaceId(4),
                configure: WindowConfigure {
                    serial: ConfigureSerial(7),
                    width: 1024.0,
                    height: 768.0,
                    depth: 240.0,
                    flags: WindowStateFlags {
                        focused: true,
                        maximized: false,
                        fullscreen: false,
                        floating: false,
                        float_pinned: false,
                        urgent: false,
                        resizing: true,
                    },
                },
            },
            CompositorMessage::Visibility {
                surface: SurfaceId(4),
                visible: false,
            },
            CompositorMessage::Focus {
                surface: SurfaceId(4),
                focused: true,
            },
            CompositorMessage::CloseRequested {
                surface: SurfaceId(4),
            },
        ];
        for event in inputs {
            msgs.push(CompositorMessage::Input {
                surface: SurfaceId(4),
                event,
            });
        }

        for msg in msgs {
            let json = serde_json::to_string(&msg).expect("serialize CompositorMessage");
            let parsed: CompositorMessage =
                serde_json::from_str(&json).expect("deserialize CompositorMessage");
            assert_eq!(parsed, msg);
        }
    }

    #[test]
    fn content_kind_and_external_texture_desc_roundtrip() {
        for kind in [
            ContentKind::CellGrid,
            ContentKind::Scene3D,
            ContentKind::UiTree,
            ContentKind::ExternalTexture,
        ] {
            let json = serde_json::to_string(&kind).expect("serialize ContentKind");
            let parsed: ContentKind = serde_json::from_str(&json).expect("deserialize ContentKind");
            assert_eq!(parsed, kind);
        }

        let desc = ExternalTextureDesc {
            texture_id: 77,
            width: 1600,
            height: 1000,
            expect_px: (1600, 1000),
            premultiplied: true,
        };
        let json = serde_json::to_string(&desc).expect("serialize ExternalTextureDesc");
        let parsed: ExternalTextureDesc =
            serde_json::from_str(&json).expect("deserialize ExternalTextureDesc");
        assert_eq!(parsed, desc);
    }

    #[test]
    fn surface_provider_trait_defaults_and_send_bound() {
        struct DummyProvider {
            id: SurfaceId,
            meta: SurfaceMeta,
            received: Vec<CompositorMessage>,
        }

        impl SurfaceProvider for DummyProvider {
            fn surface_id(&self) -> SurfaceId {
                self.id
            }

            fn meta(&self) -> &SurfaceMeta {
                &self.meta
            }

            fn poll(&mut self, _dt_secs: f32) -> Vec<SurfaceMessage> {
                Vec::new()
            }

            fn handle_message(&mut self, msg: CompositorMessage) {
                self.received.push(msg);
            }
        }

        assert_send::<DummyProvider>();
        assert_send::<Box<dyn SurfaceProvider>>();

        let mut p = DummyProvider {
            id: SurfaceId(1),
            meta: SurfaceMeta::default(),
            received: Vec::new(),
        };
        assert_eq!(p.surface_id(), SurfaceId(1));
        assert!(p.cell_screen().is_none());
        assert!(p.external_texture().is_none());
        assert!(p.poll(0.016).is_empty());
        p.handle_message(CompositorMessage::Focus {
            surface: SurfaceId(1),
            focused: true,
        });
        assert_eq!(p.received.len(), 1);
    }

    #[test]
    fn update_meta_app_id_wire_compat_and_roundtrip() {
        // Legacy JSON without `app_id` must deserialize cleanly with `app_id: None`.
        let legacy =
            r#"{"UpdateMeta":{"surface":10,"title":"hi","urgent":null,"constraints":null}}"#;
        let parsed: SurfaceMessage = serde_json::from_str(legacy).expect("parse legacy UpdateMeta");
        assert_eq!(
            parsed,
            SurfaceMessage::UpdateMeta {
                surface: SurfaceId(10),
                title: Some("hi".to_owned()),
                app_id: None,
                urgent: None,
                constraints: None,
            }
        );
        // When `app_id` is None, it is omitted from serialized JSON for wire compatibility.
        let serialized = serde_json::to_string(&parsed).expect("serialize");
        assert!(
            !serialized.contains("app_id"),
            "unexpected app_id: {serialized}"
        );

        let with_app_id = SurfaceMessage::UpdateMeta {
            surface: SurfaceId(10),
            title: None,
            app_id: Some("glyph.desk".to_owned()),
            urgent: None,
            constraints: None,
        };
        let json = serde_json::to_string(&with_app_id).expect("serialize with app_id");
        let back: SurfaceMessage = serde_json::from_str(&json).expect("deserialize with app_id");
        assert_eq!(back, with_app_id);
    }

    #[test]
    fn pixel_frame_validate_checks_bounds_stride_length_and_overflow() {
        let valid = PixelFrame {
            width: 4,
            height: 3,
            stride: 20,
            format: PixelFormat::Bgra8,
            premultiplied: true,
            data: vec![0; 60],
        };
        assert!(valid.validate(64).is_ok());

        let mut zero_w = valid.clone();
        zero_w.width = 0;
        assert!(zero_w.validate(64).is_err());

        let mut too_big = valid.clone();
        too_big.height = 65;
        assert!(too_big.validate(64).is_err());

        let mut bad_stride = valid.clone();
        bad_stride.stride = 12;
        assert!(bad_stride.validate(64).is_err());

        let mut short = valid.clone();
        short.data.truncate(59);
        assert!(short.validate(64).is_err());

        // Wide `width * 4` check (must widen to `u64` so `u32::MAX * 4` does not wrap and pass
        // the stride check).
        let huge_width = PixelFrame {
            width: u32::MAX,
            height: 2,
            stride: u32::MAX,
            format: PixelFormat::Rgba8,
            premultiplied: false,
            data: vec![0; 16],
        };
        let err = huge_width
            .validate(u32::MAX)
            .expect_err("u32::MAX width must fail stride check without u32 wrap");
        assert!(err.contains("stride"), "{err}");

        // Wide `stride * height` check (must widen to `u64` so `u32 * u32` does not wrap and pass
        // the data-length check).
        let huge_bytes = PixelFrame {
            width: 1,
            height: u32::MAX,
            stride: u32::MAX,
            format: PixelFormat::Rgba8,
            premultiplied: false,
            data: vec![0; 16],
        };
        let err = huge_bytes
            .validate(u32::MAX)
            .expect_err("u32::MAX stride * height must fail data-length check without u32 wrap");
        assert!(err.contains("needs"), "{err}");
    }

    #[test]
    fn pixel_batch_validate_checks_overflow_rects_and_full_vs_partial_coverage() {
        let rect = |x: u32, y: u32, w: u32, h: u32| PixelRectUpdate {
            x,
            y,
            width: w,
            height: h,
            stride: w * 4,
            data: vec![0; (w * h * 4) as usize],
        };
        let base = |full_frame: bool, rects: Vec<PixelRectUpdate>| PixelBatch {
            batch_seq: 1,
            surface_gen: 1,
            layer: 0,
            width: 8,
            height: 8,
            scale_fp8: 256,
            format: PixelFormat::Bgra8,
            color_space: ColorSpace::Srgb,
            premultiplied: true,
            full_frame,
            ack_configure: None,
            rects,
        };

        // Valid single-rect FULL_FRAME and 2-rect full cover.
        assert!(base(true, vec![rect(0, 0, 8, 8)]).validate(64).is_ok());
        assert!(base(true, vec![rect(0, 0, 8, 4), rect(0, 4, 8, 4)])
            .validate(64)
            .is_ok());

        // Partial rect rejected when full_frame == true, accepted when full_frame == false.
        assert!(base(true, vec![rect(0, 0, 4, 8)]).validate(64).is_err());
        assert!(base(false, vec![rect(0, 0, 4, 8)]).validate(64).is_ok());

        // Out-of-bounds rect including u32::MAX overflow.
        let mut oob = base(false, vec![rect(6, 0, 4, 4)]);
        assert!(oob.validate(64).is_err());
        oob.rects[0].x = u32::MAX;
        assert!(oob.validate(64).is_err());

        // Zero scale, empty rects, non-sRGB color space, over max_dim.
        let mut zero_scale = base(false, vec![rect(0, 0, 2, 2)]);
        zero_scale.scale_fp8 = 0;
        assert!(zero_scale.validate(64).is_err());
        assert!(base(false, vec![]).validate(64).is_err());
        let mut p3 = base(false, vec![rect(0, 0, 2, 2)]);
        p3.color_space = ColorSpace::DisplayP3;
        assert!(p3.validate(64).is_err());
        assert!(base(true, vec![rect(0, 0, 8, 8)]).validate(4).is_err());
    }
}
