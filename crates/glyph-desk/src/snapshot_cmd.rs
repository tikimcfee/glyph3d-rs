//! One-shot `stage.desk.snapshot/v1` worker and `g3d-desk shot` CLI client.

use std::fs;
use std::io::Write as _;
use std::os::unix::net::UnixStream;
use std::path::Path;

use glyph_media::{
    read_snapshot_reply, write_snapshot_request, SnapshotFormat, SnapshotRequest, CAP_DESK_SNAPSHOT,
};

use crate::data_sock::{open_reliable_stream, resolve_data_socket};

/// Serve one incoming `stage.desk.snapshot/v1` request on `stream`.
///
/// # Errors
/// Returns an error on socket framing failure.
pub(crate) fn run_snapshot_worker(
    mut stream: UnixStream,
    test_pattern: bool,
) -> Result<(), String> {
    let req = glyph_media::read_snapshot_request(&mut stream)
        .map_err(|e| format!("read snapshot req: {e}"))?;

    let frame = if test_pattern {
        let w = 1280u32;
        let h = 720u32;
        let mut rgba = vec![0u8; (w * h * 4) as usize];
        for y in 0..h {
            for x in 0..w {
                let idx = ((y * w + x) * 4) as usize;
                rgba[idx] = ((x * 255) / w) as u8;
                rgba[idx + 1] = ((y * 255) / h) as u8;
                rgba[idx + 2] = 0x80;
                rgba[idx + 3] = 0xff;
            }
        }
        Ok((w, h, rgba))
    } else {
        #[cfg(target_os = "linux")]
        {
            crate::linux::capture_single_rgba_frame(req.source.as_deref() == Some("virtual"))
        }
        #[cfg(not(target_os = "linux"))]
        {
            Err("snapshot capture for this OS lands in Phase 3 (use --test-pattern)".to_owned())
        }
    };

    match frame {
        Ok((w, h, rgba)) => {
            let (out_w, out_h, encoded) =
                encode_snapshot_rgba(w, h, rgba, req.max_width, req.format, req.quality)?;
            let reply = glyph_media::SnapshotReply {
                ok: true,
                width: out_w,
                height: out_h,
                format: req.format,
                bytes: encoded.len() as u32,
                error: None,
            };
            glyph_media::write_snapshot_reply(&mut stream, &reply, &encoded)
                .map_err(|e| format!("write snapshot reply: {e}"))
        }
        Err(err) => {
            let reply = glyph_media::SnapshotReply {
                ok: false,
                width: 0,
                height: 0,
                format: req.format,
                bytes: 0,
                error: Some(err),
            };
            let _ = glyph_media::write_snapshot_reply(&mut stream, &reply, &[]);
            Ok(())
        }
    }
}

fn encode_snapshot_rgba(
    w: u32,
    h: u32,
    rgba: Vec<u8>,
    max_width: u16,
    format: SnapshotFormat,
    quality: u8,
) -> Result<(u32, u32, Vec<u8>), String> {
    let mut img = image::RgbaImage::from_raw(w, h, rgba)
        .ok_or_else(|| format!("invalid RGBA buffer for {w}x{h}"))?;
    if max_width > 0 && w > u32::from(max_width) {
        let new_w = u32::from(max_width);
        let new_h = ((u64::from(h) * u64::from(new_w)) / u64::from(w)).max(1) as u32;
        img = image::imageops::resize(&img, new_w, new_h, image::imageops::FilterType::Triangle);
    }
    let out_w = img.width();
    let out_h = img.height();
    let mut out = Vec::new();
    match format {
        SnapshotFormat::Png => {
            let dyn_img = image::DynamicImage::ImageRgba8(img);
            let mut cursor = std::io::Cursor::new(&mut out);
            dyn_img
                .write_to(&mut cursor, image::ImageFormat::Png)
                .map_err(|e| format!("encode PNG: {e}"))?;
        }
        SnapshotFormat::Jpeg => {
            let rgb = image::DynamicImage::ImageRgba8(img).to_rgb8();
            let q = quality.clamp(10, 100);
            let mut enc = image::codecs::jpeg::JpegEncoder::new_with_quality(&mut out, q);
            enc.encode_image(&rgb)
                .map_err(|e| format!("encode JPEG: {e}"))?;
        }
    }
    Ok((out_w, out_h, out))
}

/// Dial `<host>/stage.desk.snapshot/v1` and write the encoded PNG/JPEG to `out`.
///
/// # Errors
/// Returns an error if dialing, remote capture, or file output fails.
pub(crate) fn run_shot(
    host: &str,
    out: &Path,
    max_width: u16,
    format_str: &str,
    quality: u8,
    source: Option<String>,
    data_sock: Option<&Path>,
) -> Result<(), String> {
    let sock_path = resolve_data_socket(data_sock)?;
    let format = match format_str.to_ascii_lowercase().as_str() {
        "png" => SnapshotFormat::Png,
        "jpg" | "jpeg" => SnapshotFormat::Jpeg,
        other => {
            return Err(format!(
                "unsupported snapshot format {other:?} (use png or jpeg)"
            ))
        }
    };
    let mut stream = open_reliable_stream(&sock_path, host, CAP_DESK_SNAPSHOT)?;
    let req = SnapshotRequest {
        max_width,
        format,
        quality,
        source,
        ..SnapshotRequest::default()
    };
    write_snapshot_request(&mut stream, &req).map_err(|e| format!("send snapshot req: {e}"))?;
    let (reply, bytes) =
        read_snapshot_reply(&mut stream).map_err(|e| format!("read snapshot reply: {e}"))?;
    if !reply.ok {
        return Err(format!(
            "remote snapshot failed: {}",
            reply.error.unwrap_or_else(|| "unknown error".to_owned())
        ));
    }
    let mut f = fs::File::create(out).map_err(|e| format!("create {}: {e}", out.display()))?;
    f.write_all(&bytes)
        .map_err(|e| format!("write {}: {e}", out.display()))?;
    println!(
        "saved {}x{} {:?} ({} bytes) -> {}",
        reply.width,
        reply.height,
        reply.format,
        bytes.len(),
        out.display()
    );
    Ok(())
}
