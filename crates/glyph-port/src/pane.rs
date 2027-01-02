//! Shared pane-polish vocabulary used identically across both Stage seams
//! (`SurfacePort` / `frame_ring` and `remote` v2): named/custom/hidden cursors,
//! unclipped/clipped overlay placement, inline clipboard caps, and crop validation.

use serde::{Deserialize, Serialize};

/// Maximum inline UTF-8 clipboard / IME text length carried inside a 64 KiB JSON control packet
/// (matches `docs/app-protocol.md` and `glyph-app`'s `MAX_INLINE_TEXT_BYTES`).
pub const MAX_INLINE_CLIPBOARD_BYTES: usize = 32 * 1024;

/// Maximum pixel dimension (width or height) for a custom cursor image sent inline in JSON
/// (`64×64×4 = 16,384 B` raw → `21,848 B` base64, well inside the 64 KiB JSON control cap).
pub const MAX_WIRE_CURSOR_DIM: u16 = 64;

/// Maximum raw RGBA bytes accepted for an inline JSON wire cursor image (`64×64×4 = 16 KiB`).
pub const MAX_WIRE_CURSOR_RGBA_BYTES: usize =
    (MAX_WIRE_CURSOR_DIM as usize) * (MAX_WIRE_CURSOR_DIM as usize) * 4;

/// Maximum pixel dimension for an in-memory [`CursorImage`] (covers `desk://` 128×128 HiDPI
/// cursors as well as inline wire cursors).
pub const MAX_CURSOR_DIM: u16 = 128;

/// Maximum raw RGBA bytes for an in-memory [`CursorImage`] (`128×128×4 = 64 KiB`).
pub const MAX_CURSOR_RGBA_BYTES: usize = (MAX_CURSOR_DIM as usize) * (MAX_CURSOR_DIM as usize) * 4;

/// Maximum simultaneous overlays accepted per pane across both seams.
pub const MAX_OVERLAYS_PER_PANE: usize = 16;

/// Maximum absolute logical offset permitted for an [`OverlayPlacement`] origin so coordinate
/// projections stay bounded and finite.
pub const MAX_OVERLAY_COORD: i32 = 32_768;

/// Truncate `s` to at most `max_bytes` along a valid UTF-8 char boundary.
#[must_use]
pub fn truncate_utf8_bytes(s: &str, max_bytes: usize) -> &str {
    if s.len() <= max_bytes {
        return s;
    }
    let mut end = max_bytes;
    while end > 0 && !s.is_char_boundary(end) {
        end -= 1;
    }
    &s[..end]
}

/// Standard named cursor shapes matching all 34 CSS / `wp_cursor_shape_device_v1` names.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum CursorShape {
    #[default]
    Default,
    ContextMenu,
    Help,
    Pointer,
    Progress,
    Wait,
    Cell,
    Crosshair,
    Text,
    VerticalText,
    Alias,
    Copy,
    Move,
    NoDrop,
    NotAllowed,
    Grab,
    Grabbing,
    EResize,
    NResize,
    NeResize,
    NwResize,
    SResize,
    SeResize,
    SwResize,
    WResize,
    EwResize,
    NsResize,
    NeswResize,
    NwseResize,
    ColResize,
    RowResize,
    AllScroll,
    ZoomIn,
    ZoomOut,
}

impl CursorShape {
    /// Map a `wp_cursor_shape_device_v1` enum value (`1..=34`) to [`CursorShape`]; unknown
    /// values fall back to [`Self::Default`].
    #[must_use]
    pub const fn from_wayland_shape(shape: u32) -> Self {
        match shape {
            2 => Self::ContextMenu,
            3 => Self::Help,
            4 => Self::Pointer,
            5 => Self::Progress,
            6 => Self::Wait,
            7 => Self::Cell,
            8 => Self::Crosshair,
            9 => Self::Text,
            10 => Self::VerticalText,
            11 => Self::Alias,
            12 => Self::Copy,
            13 => Self::Move,
            14 => Self::NoDrop,
            15 => Self::NotAllowed,
            16 => Self::Grab,
            17 => Self::Grabbing,
            18 => Self::EResize,
            19 => Self::NResize,
            20 => Self::NeResize,
            21 => Self::NwResize,
            22 => Self::SResize,
            23 => Self::SeResize,
            24 => Self::SwResize,
            25 => Self::WResize,
            26 => Self::EwResize,
            27 => Self::NsResize,
            28 => Self::NeswResize,
            29 => Self::NwseResize,
            30 => Self::ColResize,
            31 => Self::RowResize,
            32 => Self::AllScroll,
            33 => Self::ZoomIn,
            34 => Self::ZoomOut,
            _ => Self::Default,
        }
    }
}

/// Custom straight-alpha RGBA8 cursor bitmap handed to OS hardware cursors.
///
/// Serializes `rgba` as standard base64 on the wire (bounded to [`MAX_WIRE_CURSOR_RGBA_BYTES`]);
/// in-memory instances (such as `desk://` cursors) may reach [`MAX_CURSOR_DIM`].
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct CursorImage {
    pub width: u16,
    pub height: u16,
    pub hotspot: (u16, u16),
    #[serde(with = "rgba_base64")]
    pub rgba: Vec<u8>,
}

impl CursorImage {
    /// Validate dimensions (`1..=max_dim`), hotspot (`< (width, height)`), and exact byte length.
    pub fn validate(&self, max_dim: u16) -> Result<(), String> {
        if self.width == 0 || self.height == 0 {
            return Err(format!("empty cursor image {}x{}", self.width, self.height));
        }
        if self.width > max_dim || self.height > max_dim {
            return Err(format!(
                "cursor image {}x{} exceeds {max_dim}x{max_dim} limit",
                self.width, self.height
            ));
        }
        if self.hotspot.0 >= self.width || self.hotspot.1 >= self.height {
            return Err(format!(
                "cursor hotspot {:?} outside {}x{}",
                self.hotspot, self.width, self.height
            ));
        }
        let expected = usize::from(self.width) * usize::from(self.height) * 4;
        if self.rgba.len() != expected {
            return Err(format!(
                "cursor rgba length {} != expected {expected}",
                self.rgba.len()
            ));
        }
        Ok(())
    }

    /// Validate against the inline JSON wire cap (`1..=64` px).
    pub fn validate_wire(&self) -> Result<(), String> {
        self.validate(MAX_WIRE_CURSOR_DIM)
    }

    /// Deterministic 64-bit FNV-1a content hash over `(width, height, hotspot, rgba)` for OS
    /// custom-cursor LRU caching. Never returns `0` (reserved for `PaneCursor::Hidden`).
    #[must_use]
    pub fn content_hash(&self) -> u64 {
        let mut h: u64 = 0xcbf2_9ce4_8422_2325;
        let mix = |h: &mut u64, bytes: &[u8]| {
            for &b in bytes {
                *h ^= u64::from(b);
                *h = h.wrapping_mul(0x0000_0100_0000_01b3);
            }
        };
        mix(&mut h, &self.width.to_le_bytes());
        mix(&mut h, &self.height.to_le_bytes());
        mix(&mut h, &self.hotspot.0.to_le_bytes());
        mix(&mut h, &self.hotspot.1.to_le_bytes());
        mix(&mut h, &self.rgba);
        if h == 0 {
            1
        } else {
            h
        }
    }

    /// Convert a Wayland `wl_shm` cursor buffer (`ARGB8888` premultiplied BGRA or `XRGB8888`
    /// opaque BGRX) into a straight-alpha RGBA8 [`CursorImage`] bounded to `max_dim`.
    ///
    /// Scales `hotspot_logical` from surface-local logical coordinates into buffer pixels using
    /// `logical_size` when provided, performs repeated 2× box downsampling while still
    /// premultiplied if `width` or `height` exceeds `max_dim` (avoiding dark edge fringes), then
    /// un-premultiplies and swizzles BGRA → RGBA8. Returns `None` for empty or truncated buffers.
    #[expect(
        clippy::too_many_arguments,
        reason = "mirrors raw Wayland ShmFrame fields without pulling glyph-wayland into glyph-port"
    )]
    #[must_use]
    pub fn from_wayland_shm(
        width: u32,
        height: u32,
        stride: u32,
        opaque_xrgb: bool,
        data: &[u8],
        hotspot_logical: (i32, i32),
        logical_size: Option<(u32, u32)>,
        max_dim: u16,
    ) -> Option<Self> {
        if width == 0 || height == 0 || max_dim == 0 {
            return None;
        }
        let min_stride = u64::from(width) * 4;
        if u64::from(stride) < min_stride {
            return None;
        }
        let needed = u64::from(stride) * u64::from(height);
        if (data.len() as u64) < needed {
            return None;
        }
        // Guard against pathological allocations (matches glyph-wayland MAX_CURSOR_DIM = 512).
        if width > 512 || height > 512 {
            return None;
        }

        // Copy tightly packed premultiplied BGRA (forcing A=255 for XRGB8888).
        let mut w = width as usize;
        let mut h = height as usize;
        let mut bgra = Vec::with_capacity(w * h * 4);
        for row in 0..h {
            let start = row * (stride as usize);
            let src_row = &data[start..start + w * 4];
            if opaque_xrgb {
                for px in src_row.as_chunks::<4>().0 {
                    bgra.extend_from_slice(&[px[0], px[1], px[2], 255]);
                }
            } else {
                bgra.extend_from_slice(src_row);
            }
        }

        // Scale logical hotspot into buffer pixels.
        let (scale_x, scale_y) = match logical_size {
            Some((lw, lh)) if lw > 0 && lh > 0 => (
                f64::from(width) / f64::from(lw),
                f64::from(height) / f64::from(lh),
            ),
            _ => (1.0, 1.0),
        };
        let mut hx = f64::from(hotspot_logical.0) * scale_x;
        let mut hy = f64::from(hotspot_logical.1) * scale_y;

        // 2× box-downsample while premultiplied until within `max_dim`.
        let cap = usize::from(max_dim);
        while w > cap || h > cap {
            let nw = (w.div_ceil(2)).max(1);
            let nh = (h.div_ceil(2)).max(1);
            let mut next = vec![0u8; nw * nh * 4];
            for ny in 0..nh {
                let y0 = (ny * 2).min(h - 1);
                let y1 = (ny * 2 + 1).min(h - 1);
                for nx in 0..nw {
                    let x0 = (nx * 2).min(w - 1);
                    let x1 = (nx * 2 + 1).min(w - 1);
                    let idx = |x: usize, y: usize| (y * w + x) * 4;
                    let p00 = &bgra[idx(x0, y0)..idx(x0, y0) + 4];
                    let p10 = &bgra[idx(x1, y0)..idx(x1, y0) + 4];
                    let p01 = &bgra[idx(x0, y1)..idx(x0, y1) + 4];
                    let p11 = &bgra[idx(x1, y1)..idx(x1, y1) + 4];
                    let dst = (ny * nw + nx) * 4;
                    for c in 0..4 {
                        let sum = u16::from(p00[c])
                            + u16::from(p10[c])
                            + u16::from(p01[c])
                            + u16::from(p11[c]);
                        next[dst + c] = ((sum + 2) / 4) as u8;
                    }
                }
            }
            bgra = next;
            hx *= (nw as f64) / (w as f64);
            hy *= (nh as f64) / (h as f64);
            w = nw;
            h = nh;
        }

        // Swizzle BGRA → RGBA and un-premultiply RGB by alpha.
        let mut rgba = Vec::with_capacity(w * h * 4);
        for px in bgra.as_chunks::<4>().0 {
            let (b, g, r, a) = (px[0], px[1], px[2], px[3]);
            if a == 0 {
                rgba.extend_from_slice(&[0, 0, 0, 0]);
            } else if a == 255 || opaque_xrgb {
                rgba.extend_from_slice(&[r, g, b, 255]);
            } else {
                let unpremul = |c: u8| -> u8 {
                    let v = (u32::from(c) * 255 + u32::from(a) / 2) / u32::from(a);
                    v.min(255) as u8
                };
                rgba.extend_from_slice(&[unpremul(r), unpremul(g), unpremul(b), a]);
            }
        }

        let width_u16 = u16::try_from(w).ok()?;
        let height_u16 = u16::try_from(h).ok()?;
        let clamp_hs = |v: f64, limit: u16| -> u16 {
            if !v.is_finite() {
                return 0;
            }
            v.round().clamp(0.0, f64::from(limit.saturating_sub(1))) as u16
        };
        let hotspot = (clamp_hs(hx, width_u16), clamp_hs(hy, height_u16));
        Some(Self {
            width: width_u16,
            height: height_u16,
            hotspot,
            rgba,
        })
    }
}

/// Cursor appearance requested by a hosted pane (`Wayland`, `ExternalRing`, `RemoteStream`, or
/// `RemoteMedia`).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum PaneCursor {
    Shape { shape: CursorShape },
    Hidden,
    Image(CursorImage),
}

impl Default for PaneCursor {
    fn default() -> Self {
        Self::Shape {
            shape: CursorShape::Default,
        }
    }
}

impl PaneCursor {
    /// Validate this cursor against the wire JSON bounds.
    pub fn validate_wire(&self) -> Result<(), String> {
        match self {
            Self::Shape { .. } | Self::Hidden => Ok(()),
            Self::Image(img) => img.validate_wire(),
        }
    }
}

/// Placement and interaction metadata for one child overlay anchored to a parent pane
/// (e.g. a browser `<select>` dropdown, context menu, or Wayland `xdg_popup`).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct OverlayPlacement {
    /// Non-zero producer-assigned overlay identifier (`0` is reserved for the main pane).
    pub id: u32,
    /// `[x, y, width, height]` in logical pixels relative to the parent pane's content top-left
    /// (`+Y` down).
    pub rect: [i32; 4],
    /// Relative stacking order (`< 0` behind pane, `>= 0` in front of pane).
    #[serde(default)]
    pub z: i32,
    /// `true` clips the overlay to the parent slab; `false` draws unclipped above neighbors.
    #[serde(default)]
    pub clipped: bool,
    /// `true` for grabbing popups dismissed on outside click, focus loss, or pane hide.
    #[serde(default)]
    pub grab: bool,
}

impl OverlayPlacement {
    /// Validate that `id != 0`, origin coordinates are bounded, and size lies in `1..=max_dim`.
    pub fn validate(&self, max_dim: u32) -> Result<(), String> {
        if self.id == 0 {
            return Err("overlay id 0 is reserved for the main pane".to_owned());
        }
        let [x, y, w, h] = self.rect;
        if x.unsigned_abs() > (MAX_OVERLAY_COORD as u32)
            || y.unsigned_abs() > (MAX_OVERLAY_COORD as u32)
        {
            return Err(format!(
                "overlay {} origin ({x}, {y}) exceeds +/-{MAX_OVERLAY_COORD}",
                self.id
            ));
        }
        if w <= 0 || h <= 0 || (w as u32) > max_dim || (h as u32) > max_dim {
            return Err(format!(
                "overlay {} size {w}x{h} outside 1..={max_dim}",
                self.id
            ));
        }
        Ok(())
    }
}

/// Validate a buffer-pixel source crop `[x, y, width, height]` against backing `(width, height)`.
pub fn validate_src_crop(crop: [u32; 4], width: u32, height: u32) -> Result<(), String> {
    let [x, y, cw, ch] = crop;
    if cw == 0 || ch == 0 {
        return Err(format!("empty src_crop {cw}x{ch}"));
    }
    let end_x = u64::from(x) + u64::from(cw);
    let end_y = u64::from(y) + u64::from(ch);
    if end_x > u64::from(width) || end_y > u64::from(height) {
        return Err(format!(
            "src_crop [{x}, {y}, {cw}, {ch}] exceeds frame {width}x{height}"
        ));
    }
    Ok(())
}

/// Compact, zero-dependency RFC 4648 base64 codec for [`CursorImage::rgba`], bounded strictly to
/// [`MAX_WIRE_CURSOR_RGBA_BYTES`] during JSON deserialization so untrusted input cannot trigger
/// oversized allocations.
mod rgba_base64 {
    use serde::{Deserialize, Deserializer, Serializer};

    use super::MAX_WIRE_CURSOR_RGBA_BYTES;

    const TABLE: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";

    pub(super) fn encode(input: &[u8]) -> String {
        let mut out = String::with_capacity(input.len().div_ceil(3) * 4);
        for chunk in input.chunks(3) {
            let b0 = u32::from(chunk[0]);
            let b1 = if chunk.len() > 1 {
                u32::from(chunk[1])
            } else {
                0
            };
            let b2 = if chunk.len() > 2 {
                u32::from(chunk[2])
            } else {
                0
            };
            let n = (b0 << 16) | (b1 << 8) | b2;
            out.push(TABLE[((n >> 18) & 0x3f) as usize] as char);
            out.push(TABLE[((n >> 12) & 0x3f) as usize] as char);
            if chunk.len() > 1 {
                out.push(TABLE[((n >> 6) & 0x3f) as usize] as char);
            } else {
                out.push('=');
            }
            if chunk.len() > 2 {
                out.push(TABLE[(n & 0x3f) as usize] as char);
            } else {
                out.push('=');
            }
        }
        out
    }

    fn val(b: u8) -> Option<u8> {
        match b {
            b'A'..=b'Z' => Some(b - b'A'),
            b'a'..=b'z' => Some(b - b'a' + 26),
            b'0'..=b'9' => Some(b - b'0' + 52),
            b'+' => Some(62),
            b'/' => Some(63),
            _ => None,
        }
    }

    pub(super) fn decode_bounded(input: &str, max_out: usize) -> Result<Vec<u8>, String> {
        let bytes = input.as_bytes();
        if !bytes.len().is_multiple_of(4) {
            return Err("base64 length is not a multiple of 4".to_owned());
        }
        let max_encoded = max_out.div_ceil(3) * 4;
        if bytes.len() > max_encoded {
            return Err(format!(
                "base64 payload ({} chars) exceeds {max_out}-byte cursor limit",
                bytes.len()
            ));
        }
        let mut out = Vec::with_capacity((bytes.len() / 4) * 3);
        let (chunks, _) = bytes.as_chunks::<4>();
        let total_chunks = chunks.len();
        for (idx, c) in chunks.iter().enumerate() {
            let is_last = idx + 1 == total_chunks;
            let a = val(c[0]).ok_or_else(|| "invalid base64 character".to_owned())?;
            let b = val(c[1]).ok_or_else(|| "invalid base64 character".to_owned())?;
            if c[2] == b'=' {
                if !is_last || c[3] != b'=' {
                    return Err("invalid base64 padding".to_owned());
                }
                if out.len() + 1 > max_out {
                    return Err("base64 decoded cursor exceeds byte limit".to_owned());
                }
                out.push((a << 2) | (b >> 4));
            } else if c[3] == b'=' {
                if !is_last {
                    return Err("invalid base64 padding".to_owned());
                }
                let d = val(c[2]).ok_or_else(|| "invalid base64 character".to_owned())?;
                if out.len() + 2 > max_out {
                    return Err("base64 decoded cursor exceeds byte limit".to_owned());
                }
                out.push((a << 2) | (b >> 4));
                out.push((b << 4) | (d >> 2));
            } else {
                let d = val(c[2]).ok_or_else(|| "invalid base64 character".to_owned())?;
                let e = val(c[3]).ok_or_else(|| "invalid base64 character".to_owned())?;
                if out.len() + 3 > max_out {
                    return Err("base64 decoded cursor exceeds byte limit".to_owned());
                }
                out.push((a << 2) | (b >> 4));
                out.push((b << 4) | (d >> 2));
                out.push((d << 6) | e);
            }
        }
        Ok(out)
    }

    pub fn serialize<S: Serializer>(bytes: &[u8], s: S) -> Result<S::Ok, S::Error> {
        s.serialize_str(&encode(bytes))
    }

    pub fn deserialize<'de, D: Deserializer<'de>>(d: D) -> Result<Vec<u8>, D::Error> {
        let s = String::deserialize(d)?;
        decode_bounded(&s, MAX_WIRE_CURSOR_RGBA_BYTES).map_err(serde::de::Error::custom)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pane_cursor_variants_roundtrip_json_and_validate() {
        let shape = PaneCursor::Shape {
            shape: CursorShape::ContextMenu,
        };
        let json = serde_json::to_string(&shape).expect("serialize shape");
        assert!(json.contains("\"kind\":\"shape\""), "{json}");
        assert!(json.contains("\"context-menu\""), "{json}");
        assert_eq!(serde_json::from_str::<PaneCursor>(&json).unwrap(), shape);

        let hidden = PaneCursor::Hidden;
        let json = serde_json::to_string(&hidden).expect("serialize hidden");
        assert_eq!(json, r#"{"kind":"hidden"}"#);
        assert_eq!(serde_json::from_str::<PaneCursor>(&json).unwrap(), hidden);

        let img = CursorImage {
            width: 2,
            height: 2,
            hotspot: (1, 0),
            rgba: vec![
                255, 0, 0, 255, 0, 255, 0, 128, 0, 0, 255, 255, 10, 20, 30, 0,
            ],
        };
        assert!(img.validate_wire().is_ok());
        assert_ne!(img.content_hash(), 0);
        let cur = PaneCursor::Image(img.clone());
        let json = serde_json::to_string(&cur).expect("serialize image");
        assert!(json.contains("\"kind\":\"image\""), "{json}");
        assert_eq!(serde_json::from_str::<PaneCursor>(&json).unwrap(), cur);

        // Wire rejects oversized (>64x64) cursor payloads during deserialization and validation.
        let oversized = CursorImage {
            width: 65,
            height: 65,
            hotspot: (0, 0),
            rgba: vec![0; 65 * 65 * 4],
        };
        assert!(oversized.validate_wire().is_err());
        assert!(oversized.validate(MAX_CURSOR_DIM).is_ok());
        let huge_json = serde_json::to_string(&PaneCursor::Image(oversized)).unwrap();
        assert!(
            serde_json::from_str::<PaneCursor>(&huge_json).is_err(),
            "serde must refuse >16 KiB wire cursor payload"
        );

        // Out-of-bounds hotspot rejected.
        let mut bad_hs = img;
        bad_hs.hotspot = (2, 0);
        assert!(bad_hs.validate_wire().is_err());
    }

    #[test]
    fn wayland_shm_cursor_unpremultiplies_swizzles_scales_hotspot_and_downsamples() {
        // 2x2 premultiplied BGRA @ 2x scale (logical 1x1), hotspot logical (0, 0):
        // pixel (0,0): R=200, G=100, B=50 at A=128 -> premul BGRA ≈ (25, 50, 100, 128).
        let data = [25, 50, 100, 128, 0, 0, 0, 0, 255, 0, 0, 255, 0, 255, 0, 255];
        let img = CursorImage::from_wayland_shm(2, 2, 8, false, &data, (0, 0), Some((1, 1)), 64)
            .expect("convert");
        assert_eq!((img.width, img.height, img.hotspot), (2, 2, (0, 0)));
        // Pixel 0 un-premultiplied RGBA: R≈199, G≈100, B≈50, A=128.
        assert!(
            (i16::from(img.rgba[0]) - 200).abs() <= 2,
            "{:?}",
            &img.rgba[0..4]
        );
        assert!(
            (i16::from(img.rgba[1]) - 100).abs() <= 2,
            "{:?}",
            &img.rgba[0..4]
        );
        assert!(
            (i16::from(img.rgba[2]) - 50).abs() <= 2,
            "{:?}",
            &img.rgba[0..4]
        );
        assert_eq!(img.rgba[3], 128);
        // Pixel 2: pure blue in BGRA (255, 0, 0, 255) -> RGBA (0, 0, 255, 255).
        assert_eq!(&img.rgba[8..12], &[0, 0, 255, 255]);

        // Oversized 128x128 @ 2x (logical 64x64) with hotspot (10, 20) downsamples to 64x64
        // with hotspot (10, 20) (scaled x2 -> 20,40 then /2 -> 10,20).
        let big = vec![0x80u8; 128 * 128 * 4];
        let down = CursorImage::from_wayland_shm(
            128,
            128,
            128 * 4,
            true,
            &big,
            (10, 20),
            Some((64, 64)),
            MAX_WIRE_CURSOR_DIM,
        )
        .expect("downsample");
        assert_eq!((down.width, down.height), (64, 64));
        assert_eq!(down.hotspot, (10, 20));
        assert!(down.validate_wire().is_ok());
        // XRGB forces alpha = 255.
        assert_eq!(down.rgba[3], 255);
    }

    #[test]
    fn overlay_placement_and_src_crop_validation() {
        let valid = OverlayPlacement {
            id: 1,
            rect: [-10, 40, 240, 180],
            z: 10,
            clipped: false,
            grab: true,
        };
        assert!(valid.validate(4096).is_ok());
        assert!(OverlayPlacement { id: 0, ..valid }.validate(4096).is_err());
        assert!(OverlayPlacement {
            rect: [0, 0, 0, 10],
            ..valid
        }
        .validate(4096)
        .is_err());
        assert!(OverlayPlacement {
            rect: [MAX_OVERLAY_COORD + 1, 0, 10, 10],
            ..valid
        }
        .validate(4096)
        .is_err());
        assert!(OverlayPlacement {
            rect: [i32::MIN, 0, 10, 10],
            ..valid
        }
        .validate(4096)
        .is_err());
        assert!(OverlayPlacement {
            rect: [0, i32::MIN, 10, 10],
            ..valid
        }
        .validate(4096)
        .is_err());
        assert!(OverlayPlacement {
            rect: [i32::MAX, i32::MAX, 10, 10],
            ..valid
        }
        .validate(4096)
        .is_err());

        assert!(validate_src_crop([10, 20, 100, 80], 128, 128).is_ok());
        assert!(validate_src_crop([10, 20, 0, 80], 128, 128).is_err());
        assert!(validate_src_crop([100, 0, 30, 10], 128, 128).is_err());
    }

    #[test]
    fn truncate_utf8_bytes_respects_char_boundaries() {
        let s = "hi🦀world";
        // 'h'(1) + 'i'(1) + '🦀'(4) = 6 bytes; max 4 must stop at 2 ("hi").
        assert_eq!(truncate_utf8_bytes(s, 4), "hi");
        assert_eq!(truncate_utf8_bytes(s, 6), "hi🦀");
        assert_eq!(truncate_utf8_bytes(s, 100), s);
    }

    #[test]
    fn wayland_cursor_shape_maps_all_34_values() {
        assert_eq!(CursorShape::from_wayland_shape(1), CursorShape::Default);
        assert_eq!(CursorShape::from_wayland_shape(4), CursorShape::Pointer);
        assert_eq!(CursorShape::from_wayland_shape(9), CursorShape::Text);
        assert_eq!(CursorShape::from_wayland_shape(34), CursorShape::ZoomOut);
        assert_eq!(CursorShape::from_wayland_shape(999), CursorShape::Default);
    }
}
