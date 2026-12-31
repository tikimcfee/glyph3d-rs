//! Minimal PNG RGBA8 encode/decode helpers backed directly by the `png` crate.
//!
//! Replaces the heavy `image` meta-crate across the renderer and Stage workspace graph while
//! matching `image::save_buffer(..., ColorType::Rgba8)` byte-for-byte (`Compression::Fast`,
//! `Filter::Adaptive`, 8-bit RGBA) so golden pixel baselines remain identical.

use std::fs::File;
use std::io::{BufReader, BufWriter, Cursor, Write};
use std::path::Path;

/// Tightly packed 8-bit RGBA image buffer (`width * height * 4` bytes, row-major).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RgbaImage {
    width: u32,
    height: u32,
    data: Vec<u8>,
}

impl RgbaImage {
    /// Construct an image from a tightly packed RGBA8 buffer, returning `None` on size mismatch.
    #[must_use]
    pub fn from_raw(width: u32, height: u32, data: Vec<u8>) -> Option<Self> {
        let expected = expected_rgba_len(width, height)?;
        if data.len() != expected {
            return None;
        }
        Some(Self {
            width,
            height,
            data,
        })
    }

    /// Image width in pixels.
    #[inline]
    #[must_use]
    pub const fn width(&self) -> u32 {
        self.width
    }

    /// Image height in pixels.
    #[inline]
    #[must_use]
    pub const fn height(&self) -> u32 {
        self.height
    }

    /// Image dimensions `(width, height)` in pixels.
    #[inline]
    #[must_use]
    pub const fn dimensions(&self) -> (u32, u32) {
        (self.width, self.height)
    }

    /// Borrow the tightly packed RGBA8 pixel slice.
    #[inline]
    #[must_use]
    pub fn as_raw(&self) -> &[u8] {
        &self.data
    }

    /// Consume the image and return the underlying tightly packed RGBA8 buffer.
    #[inline]
    #[must_use]
    pub fn into_raw(self) -> Vec<u8> {
        self.data
    }

    /// Read the RGBA pixel at `(x, y)`.
    ///
    /// # Panics
    /// Panics if `x >= self.width()` or `y >= self.height()`.
    #[inline]
    #[must_use]
    pub fn get_pixel(&self, x: u32, y: u32) -> [u8; 4] {
        assert!(
            x < self.width && y < self.height,
            "pixel ({x}, {y}) out of bounds for {}x{}",
            self.width,
            self.height
        );
        let idx = ((y as usize) * (self.width as usize) + (x as usize)) * 4;
        [
            self.data[idx],
            self.data[idx + 1],
            self.data[idx + 2],
            self.data[idx + 3],
        ]
    }

    /// Iterate over every RGBA pixel in row-major order.
    pub fn pixels(&self) -> impl Iterator<Item = [u8; 4]> + '_ {
        self.data.as_chunks::<4>().0.iter().copied()
    }

    /// Iterate over `(x, y, [r, g, b, a])` in row-major order.
    pub fn enumerate_pixels(&self) -> impl Iterator<Item = (u32, u32, [u8; 4])> + '_ {
        let w = self.width;
        self.pixels().enumerate().map(move |(idx, px)| {
            let x = (idx as u32) % w;
            let y = (idx as u32) / w;
            (x, y, px)
        })
    }

    /// Copy the rectangular sub-region `(x, y, width, height)` into a new [`RgbaImage`].
    ///
    /// # Panics
    /// Panics if the rectangle exceeds the image bounds.
    #[must_use]
    pub fn crop(&self, x: u32, y: u32, width: u32, height: u32) -> Self {
        assert!(
            x.checked_add(width).is_some_and(|end| end <= self.width)
                && y.checked_add(height).is_some_and(|end| end <= self.height),
            "crop ({x}, {y}, {width}x{height}) out of bounds for {}x{}",
            self.width,
            self.height
        );
        let src_stride = (self.width as usize) * 4;
        let row_bytes = (width as usize) * 4;
        let x_bytes = (x as usize) * 4;
        let mut out = Vec::with_capacity(row_bytes * (height as usize));
        for row in 0..(height as usize) {
            let start = ((y as usize) + row) * src_stride + x_bytes;
            out.extend_from_slice(&self.data[start..start + row_bytes]);
        }
        Self {
            width,
            height,
            data: out,
        }
    }

    /// Encode this image as an 8-bit RGBA PNG in memory.
    ///
    /// # Errors
    /// Returns an error if the PNG encoder fails.
    pub fn encode_png(&self) -> Result<Vec<u8>, String> {
        encode_png_rgba8(self.width, self.height, &self.data)
    }

    /// Write this image as an 8-bit RGBA PNG to `path`.
    ///
    /// # Errors
    /// Returns an error if creating `path` or encoding the PNG fails.
    pub fn save_png(&self, path: &Path) -> Result<(), String> {
        save_png_rgba8(path, self.width, self.height, &self.data)
    }
}

fn expected_rgba_len(width: u32, height: u32) -> Option<usize> {
    (width as usize)
        .checked_mul(height as usize)?
        .checked_mul(4)
}

fn write_png_rgba8_to<W: Write>(
    writer: W,
    width: u32,
    height: u32,
    rgba: &[u8],
) -> Result<(), String> {
    let expected = expected_rgba_len(width, height)
        .ok_or_else(|| format!("RGBA image size overflow for {width}x{height}"))?;
    if rgba.len() != expected {
        return Err(format!(
            "RGBA buffer size mismatch for {width}x{height}: expected {expected}, got {}",
            rgba.len()
        ));
    }
    let mut encoder = png::Encoder::new(writer, width, height);
    encoder.set_color(png::ColorType::Rgba);
    encoder.set_depth(png::BitDepth::Eight);
    // Match image 0.25's PngEncoder defaults (`CompressionType::Fast`, `FilterType::Adaptive`)
    // so golden offscreen renders stay byte-for-byte identical.
    encoder.set_compression(png::Compression::Fast);
    encoder.set_filter(png::Filter::Adaptive);
    let mut png_writer = encoder
        .write_header()
        .map_err(|e| format!("PNG header write failed: {e}"))?;
    png_writer
        .write_image_data(rgba)
        .map_err(|e| format!("PNG data write failed: {e}"))
}

/// Encode tightly packed RGBA8 pixels into a PNG byte buffer.
///
/// # Errors
/// Returns an error on buffer size mismatch or encoder failure.
pub fn encode_png_rgba8(width: u32, height: u32, rgba: &[u8]) -> Result<Vec<u8>, String> {
    let mut out = Vec::new();
    write_png_rgba8_to(&mut out, width, height, rgba)?;
    Ok(out)
}

/// Write tightly packed RGBA8 pixels directly to a PNG file at `path`.
///
/// # Errors
/// Returns an error on buffer size mismatch, file creation failure, or encoder failure.
pub fn save_png_rgba8(path: &Path, width: u32, height: u32, rgba: &[u8]) -> Result<(), String> {
    let file =
        File::create(path).map_err(|e| format!("failed to create {}: {e}", path.display()))?;
    let mut buf = BufWriter::new(file);
    write_png_rgba8_to(&mut buf, width, height, rgba)?;
    buf.flush()
        .map_err(|e| format!("failed to flush {}: {e}", path.display()))
}

fn decode_png_reader<R: std::io::BufRead + std::io::Seek>(reader: R) -> Result<RgbaImage, String> {
    let mut decoder = png::Decoder::new(reader);
    decoder.set_transformations(png::Transformations::EXPAND | png::Transformations::STRIP_16);
    let mut png_reader = decoder
        .read_info()
        .map_err(|e| format!("PNG decode header failed: {e}"))?;
    let buf_size = png_reader
        .output_buffer_size()
        .ok_or_else(|| "PNG output buffer size overflow".to_owned())?;
    let mut buf = vec![0u8; buf_size];
    let info = png_reader
        .next_frame(&mut buf)
        .map_err(|e| format!("PNG decode frame failed: {e}"))?;
    if info.bit_depth != png::BitDepth::Eight {
        return Err(format!(
            "unexpected expanded PNG bit depth {:?}",
            info.bit_depth
        ));
    }
    let raw = &buf[..info.buffer_size()];
    let pixel_count = (info.width as usize)
        .checked_mul(info.height as usize)
        .ok_or_else(|| format!("PNG dimension overflow {}x{}", info.width, info.height))?;
    let rgba = match info.color_type {
        png::ColorType::Rgba => raw.to_vec(),
        png::ColorType::Rgb => {
            let mut out = Vec::with_capacity(pixel_count * 4);
            for chunk in raw.as_chunks::<3>().0 {
                out.extend_from_slice(&[chunk[0], chunk[1], chunk[2], 255]);
            }
            out
        }
        png::ColorType::GrayscaleAlpha => {
            let mut out = Vec::with_capacity(pixel_count * 4);
            for chunk in raw.as_chunks::<2>().0 {
                out.extend_from_slice(&[chunk[0], chunk[0], chunk[0], chunk[1]]);
            }
            out
        }
        png::ColorType::Grayscale => {
            let mut out = Vec::with_capacity(pixel_count * 4);
            for &g in raw {
                out.extend_from_slice(&[g, g, g, 255]);
            }
            out
        }
        other => return Err(format!("unsupported expanded PNG color type {other:?}")),
    };
    RgbaImage::from_raw(info.width, info.height, rgba).ok_or_else(|| {
        format!(
            "decoded PNG size mismatch for {}x{}",
            info.width, info.height
        )
    })
}

/// Decode an in-memory PNG (RGBA, RGB, Grayscale, GrayscaleAlpha, Indexed/tRNS; 16-bit channels
/// are truncated to 8-bit via `png::Transformations::STRIP_16`) to RGBA8.
///
/// # Errors
/// Returns an error if the bytes are not a valid PNG.
pub fn decode_png_rgba8(bytes: &[u8]) -> Result<RgbaImage, String> {
    decode_png_reader(Cursor::new(bytes))
}

/// Open and decode a PNG file on disk to RGBA8 (16-bit channels are truncated to 8-bit via
/// `png::Transformations::STRIP_16`).
///
/// # Errors
/// Returns an error if the file cannot be opened or is not a valid PNG.
pub fn open_png_rgba8(path: &Path) -> Result<RgbaImage, String> {
    let file = File::open(path).map_err(|e| format!("failed to open {}: {e}", path.display()))?;
    decode_png_reader(BufReader::new(file)).map_err(|e| format!("{}: {e}", path.display()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rgba8_png_roundtrip_and_crop() {
        let pixels = vec![
            255, 0, 0, 255, 0, 255, 0, 128, // row 0
            0, 0, 255, 255, 10, 20, 30, 40, // row 1
        ];
        let bytes = encode_png_rgba8(2, 2, &pixels).expect("encode");
        let decoded = decode_png_rgba8(&bytes).expect("decode");
        assert_eq!(decoded.dimensions(), (2, 2));
        assert_eq!(decoded.as_raw(), pixels.as_slice());
        assert_eq!(decoded.get_pixel(1, 0), [0, 255, 0, 128]);

        let cropped = decoded.crop(1, 0, 1, 2);
        assert_eq!(cropped.dimensions(), (1, 2));
        assert_eq!(cropped.get_pixel(0, 0), [0, 255, 0, 128]);
        assert_eq!(cropped.get_pixel(0, 1), [10, 20, 30, 40]);
    }

    #[test]
    fn decode_expands_rgb_grayscale_and_indexed_trns_to_rgba8() {
        // RGB8
        let mut rgb_png = Vec::new();
        {
            let mut enc = png::Encoder::new(&mut rgb_png, 1, 1);
            enc.set_color(png::ColorType::Rgb);
            enc.set_depth(png::BitDepth::Eight);
            enc.write_header()
                .unwrap()
                .write_image_data(&[12, 34, 56])
                .unwrap();
        }
        let rgb = decode_png_rgba8(&rgb_png).expect("rgb decode");
        assert_eq!(rgb.get_pixel(0, 0), [12, 34, 56, 255]);

        // Grayscale8
        let mut gray_png = Vec::new();
        {
            let mut enc = png::Encoder::new(&mut gray_png, 1, 1);
            enc.set_color(png::ColorType::Grayscale);
            enc.set_depth(png::BitDepth::Eight);
            enc.write_header().unwrap().write_image_data(&[77]).unwrap();
        }
        let gray = decode_png_rgba8(&gray_png).expect("gray decode");
        assert_eq!(gray.get_pixel(0, 0), [77, 77, 77, 255]);

        // Indexed with tRNS
        let mut pal_png = Vec::new();
        {
            let mut enc = png::Encoder::new(&mut pal_png, 2, 1);
            enc.set_color(png::ColorType::Indexed);
            enc.set_depth(png::BitDepth::Eight);
            enc.set_palette(vec![200, 100, 50, 10, 20, 30]);
            enc.set_trns(vec![128, 255]);
            enc.write_header()
                .unwrap()
                .write_image_data(&[0, 1])
                .unwrap();
        }
        let pal = decode_png_rgba8(&pal_png).expect("indexed decode");
        assert_eq!(pal.get_pixel(0, 0), [200, 100, 50, 128]);
        assert_eq!(pal.get_pixel(1, 0), [10, 20, 30, 255]);
    }

    #[test]
    fn encode_rejects_mismatched_buffer_size() {
        assert!(encode_png_rgba8(2, 2, &[0u8; 12]).is_err());
        assert!(RgbaImage::from_raw(2, 2, vec![0u8; 12]).is_none());
    }
}
