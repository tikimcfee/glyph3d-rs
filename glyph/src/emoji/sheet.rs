//! Bake the vendored colour-emoji font into `assets/atlas/emoji-sheet.bin` (`G3ES`).
//!
//! Port of `tools/gen_emoji_sheet.py` (byte-level format: `assets/atlas/FORMAT.md`).
//! Reads `NotoColorEmoji.ttf` via [`crate::emoji::font`], writes verbatim PNG payloads
//! and lookup tables with atomic replace on generate, and independently re-parses and
//! asserts every renderer invariant in [`parse_and_assert`].

use clap::Args;
use std::collections::{HashMap, HashSet};
use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::sync::atomic::{AtomicU64, Ordering};

use crate::emoji::font::{self, EmojiFont, PNG_MAGIC};

/// `'G3ES'` little-endian (`47 33 45 53`).
pub(crate) const MAGIC: u32 = 0x5345_3347;
pub(crate) const VERSION: u32 = 1;
/// 40 u32 words = 160 bytes; words 26..=31 reserved (0), 32..=39 source font SHA-256.
pub(crate) const HEADER_WORDS: usize = 40;
/// Maximum single-dimension texture layer extent (Metal / older Vulkan floor).
pub(crate) const MAX_LAYER_PX: u32 = 8192;
/// Nominal sheet width used to choose cells per row (`SHEET_WIDTH_PX / cell_w`).
pub(crate) const SHEET_WIDTH_PX: u32 = 8192;
/// Layer width alignment in pixels so every mip level's RGBA8 row pitch stays
/// aligned to wgpu's 256-byte `COPY_BYTES_PER_ROW_ALIGNMENT`.
pub(crate) const LAYER_W_ALIGN_PX: u32 = 64;
/// Longest GSUB sequence supported by the sheet format.
pub(crate) const SEQ_MAX: usize = 9;
/// `[len, glyph, cp x SEQ_MAX]` per sequence record.
pub(crate) const SEQ_STRIDE: usize = 2 + SEQ_MAX;
/// `[glyph, layer, x, y, png_offset, png_len]` per cell record.
pub(crate) const CELL_STRIDE: usize = 6;
/// `[codepoint, glyph]` per codepoint record.
pub(crate) const CP_STRIDE: usize = 2;

/// Default committed sheet output path.
pub(crate) fn default_sheet_path() -> PathBuf {
    crate::paths::root().join("assets/atlas/emoji-sheet.bin")
}

/// Arguments for the `emoji-sheet` generator / verifier command.
#[derive(Args, Debug, Default, Clone)]
pub(crate) struct EmojiSheetArgs {
    /// Rebuild in memory, byte-compare against the committed file, assert structure;
    /// write nothing; exit non-zero on drift.
    #[arg(long)]
    pub(crate) check: bool,
    /// Override source colour-emoji font path (defaults to vendored NotoColorEmoji.ttf).
    #[arg(long)]
    pub(crate) font: Option<PathBuf>,
    /// Override output `emoji-sheet.bin` path (defaults to `assets/atlas/emoji-sheet.bin`).
    #[arg(long)]
    pub(crate) output: Option<PathBuf>,
}

/// Summary extracted independently by [`parse_and_assert`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct SheetInfo {
    pub(crate) cells: u32,
    pub(crate) cell: (u32, u32),
    pub(crate) layers: u32,
    pub(crate) layer: (u32, u32),
    pub(crate) single: usize,
    pub(crate) sequences: u32,
    pub(crate) png_bytes: u32,
    pub(crate) total: usize,
}

/// Format an integer with ASCII thousands commas (matching Python's `{n:,}`).
pub(crate) fn fmt_commas(n: u64) -> String {
    let s = n.to_string();
    let bytes = s.as_bytes();
    let mut out = String::with_capacity(s.len() + s.len() / 3);
    for (i, &b) in bytes.iter().enumerate() {
        if i > 0 && (bytes.len() - i).is_multiple_of(3) {
            out.push(',');
        }
        out.push(b as char);
    }
    out
}

/// Atomically write `data` to `path` via a same-directory temporary file and rename.
pub(crate) fn atomic_write(path: &Path, data: &[u8]) -> Result<(), String> {
    static COUNTER: AtomicU64 = AtomicU64::new(0);
    if let Some(parent) = path.parent() {
        if !parent.as_os_str().is_empty() {
            fs::create_dir_all(parent).map_err(|e| format!("{}: {e}", parent.display()))?;
        }
    }
    let file_name = path
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or("artifact");
    let seq = COUNTER.fetch_add(1, Ordering::Relaxed);
    let tmp = path.with_file_name(format!(".{file_name}.tmp.{}.{seq}", std::process::id()));
    let write_res = (|| -> std::io::Result<()> {
        let mut f = fs::File::create(&tmp)?;
        f.write_all(data)?;
        f.sync_all()?;
        Ok(())
    })();
    if let Err(e) = write_res {
        let _ = fs::remove_file(&tmp);
        return Err(format!("{}: {e}", tmp.display()));
    }
    if let Err(e) = fs::rename(&tmp, path) {
        let _ = fs::remove_file(&tmp);
        return Err(format!(
            "rename {} -> {}: {e}",
            tmp.display(),
            path.display()
        ));
    }
    Ok(())
}

/// Parse a 64-char hex SHA-256 digest into 8 little-endian `u32` words.
fn sha256_hex_to_le_words(hex: &str) -> Result<[u32; 8], String> {
    let bytes = hex.as_bytes();
    if bytes.len() != 64 {
        return Err(format!(
            "expected 64-char sha256 hex digest, got {} bytes",
            bytes.len()
        ));
    }
    let mut raw = [0u8; 32];
    for i in 0..32 {
        let hi = hex_nibble(bytes[2 * i])?;
        let lo = hex_nibble(bytes[2 * i + 1])?;
        raw[i] = (hi << 4) | lo;
    }
    let mut words = [0u32; 8];
    for i in 0..8 {
        words[i] = u32::from_le_bytes([raw[4 * i], raw[4 * i + 1], raw[4 * i + 2], raw[4 * i + 3]]);
    }
    Ok(words)
}

fn hex_nibble(b: u8) -> Result<u8, String> {
    match b {
        b'0'..=b'9' => Ok(b - b'0'),
        b'a'..=b'f' => Ok(b - b'a' + 10),
        b'A'..=b'F' => Ok(b - b'A' + 10),
        _ => Err(format!("invalid hex byte 0x{b:02x}")),
    }
}

/// Serialize `ef` into the `G3ES` binary blob.
pub(crate) fn build(ef: &EmojiFont) -> Result<Vec<u8>, String> {
    let cells: Vec<&font::Cell> = ef.cells.values().collect();
    if cells.is_empty() {
        return Err("the font has no bitmaps".to_string());
    }
    let (cw, ch) = cells[0].png_size()?;
    if cw == 0 || ch == 0 {
        return Err(format!("invalid zero cell dimension {cw}x{ch}"));
    }
    for c in &cells {
        let sz = c.png_size()?;
        if sz != (cw, ch) || (c.width, c.height) != (cw, ch) {
            return Err(format!(
                "glyph {} ({}): ({}, {}) is not the uniform cell {cw}x{ch} — \
                 the format assumes one size",
                c.glyph_id, c.name, sz.0, sz.1
            ));
        }
    }
    let (bx, by, adv) = (cells[0].bearing_x, cells[0].bearing_y, cells[0].advance);
    for c in &cells {
        if (c.bearing_x, c.bearing_y, c.advance) != (bx, by, adv) {
            return Err(format!(
                "glyph {} ({}): bearings differ; the header carries one set for every cell",
                c.glyph_id, c.name
            ));
        }
    }

    let cols = SHEET_WIDTH_PX / cw;
    if cols == 0 {
        return Err(format!(
            "cell width {cw} exceeds sheet width {SHEET_WIDTH_PX}"
        ));
    }
    let layer_w = (cols * cw).div_ceil(LAYER_W_ALIGN_PX) * LAYER_W_ALIGN_PX;
    if layer_w > MAX_LAYER_PX {
        return Err(format!(
            "padded layer width {layer_w} exceeds {MAX_LAYER_PX}"
        ));
    }
    let n_cells = u32::try_from(cells.len()).map_err(|_| "cell count overflows u32".to_string())?;
    let rows_total = n_cells.div_ceil(cols);
    let max_rows = MAX_LAYER_PX / ch;
    if max_rows == 0 {
        return Err(format!(
            "cell height {ch} exceeds max layer height {MAX_LAYER_PX}"
        ));
    }
    let layers = rows_total.div_ceil(max_rows);
    let rows_per_layer = rows_total.div_ceil(layers);
    let per_layer = cols * rows_per_layer;

    // ── cell table + PNG blob ────────────────────────────────────────────
    let mut cell_words: Vec<u32> = Vec::with_capacity(cells.len() * CELL_STRIDE);
    let mut blob: Vec<u8> = Vec::new();
    for (idx, c) in cells.iter().enumerate() {
        let i = idx as u32;
        let layer = i / per_layer;
        let r = i % per_layer;
        let row = r / cols;
        let col = r % cols;
        let png_off =
            u32::try_from(blob.len()).map_err(|_| "PNG blob exceeds 4 GiB".to_string())?;
        let png_len =
            u32::try_from(c.png.len()).map_err(|_| "PNG payload exceeds 4 GiB".to_string())?;
        cell_words.extend_from_slice(&[c.glyph_id, layer, col * cw, row * ch, png_off, png_len]);
        blob.extend_from_slice(&c.png);
    }

    // ── codepoint table: every cmap entry, sorted ────────────────────────
    let mut cp_words: Vec<u32> = Vec::with_capacity(ef.cmap.len() * CP_STRIDE);
    for (&cp, &g) in &ef.cmap {
        cp_words.push(cp);
        cp_words.push(g);
    }

    // ── sequence table: fixed stride, sorted by sequence ─────────────────
    let mut seq_words: Vec<u32> = Vec::with_capacity(ef.ligatures.len() * SEQ_STRIDE);
    for l in &ef.ligatures {
        if l.codepoints.len() > SEQ_MAX {
            return Err(format!(
                "sequence {:?} is longer than SEQ_MAX={SEQ_MAX}",
                l.codepoints
            ));
        }
        seq_words.push(l.codepoints.len() as u32);
        seq_words.push(l.glyph_id);
        seq_words.extend_from_slice(&l.codepoints);
        seq_words.resize(seq_words.len() + (SEQ_MAX - l.codepoints.len()), 0);
    }

    // ── name table: cell glyph names, offsets + 4-byte-padded blob ───────
    let mut name_words: Vec<u32> = Vec::with_capacity(cells.len() + 1);
    let mut name_blob: Vec<u8> = Vec::new();
    for c in &cells {
        name_words.push(
            u32::try_from(name_blob.len()).map_err(|_| "name blob exceeds 4 GiB".to_string())?,
        );
        name_blob.extend_from_slice(c.name.as_bytes());
    }
    name_words
        .push(u32::try_from(name_blob.len()).map_err(|_| "name blob exceeds 4 GiB".to_string())?);
    let pad = (4 - (name_blob.len() % 4)) % 4;
    name_blob.resize(name_blob.len() + pad, 0);

    // ── header ───────────────────────────────────────────────────────────
    let sha_words = sha256_hex_to_le_words(&ef.sha256)?;
    let tables_bytes = 4 * (cell_words.len() + cp_words.len() + seq_words.len() + name_words.len());
    let png_start = HEADER_WORDS * 4 + tables_bytes + name_blob.len();
    let png_start_u32 =
        u32::try_from(png_start).map_err(|_| "sheet header+tables exceed 4 GiB".to_string())?;
    let blob_len_u32 =
        u32::try_from(blob.len()).map_err(|_| "PNG blob exceeds 4 GiB".to_string())?;

    let mut hdr = Vec::with_capacity(HEADER_WORDS);
    hdr.extend_from_slice(&[
        MAGIC,
        VERSION,
        (HEADER_WORDS * 4) as u32,
        cw,
        ch,
        n_cells,
        cols,
        rows_per_layer,
        layers,
        layer_w,
        rows_per_layer * ch,
        ef.ppem,
        ef.strike_ascender as u32,
        ef.strike_descender as u32,
        bx as u32,
        by as u32,
        adv,
        ef.upem,
        ef.ascender as u32,
        ef.descender as u32,
        ef.num_glyphs,
        ef.cmap.len() as u32,
        ef.ligatures.len() as u32,
        SEQ_MAX as u32,
        png_start_u32,
        blob_len_u32,
    ]);
    hdr.resize(HEADER_WORDS - 8, 0);
    hdr.extend_from_slice(&sha_words);
    if hdr.len() != HEADER_WORDS {
        return Err(format!(
            "internal header word count {} != {HEADER_WORDS}",
            hdr.len()
        ));
    }

    let mut out = Vec::with_capacity(png_start + blob.len());
    for words in [&hdr, &cell_words, &cp_words, &seq_words, &name_words] {
        for &w in words {
            out.extend_from_slice(&w.to_le_bytes());
        }
    }
    out.extend_from_slice(&name_blob);
    if out.len() != png_start {
        return Err(format!(
            "internal PNG offset {} != expected {png_start}",
            out.len()
        ));
    }
    out.extend_from_slice(&blob);
    Ok(out)
}

fn read_u32_slice(data: &[u8], byte_off: usize, word_count: usize) -> Option<Vec<u32>> {
    let byte_len = word_count.checked_mul(4)?;
    let end = byte_off.checked_add(byte_len)?;
    let slice = data.get(byte_off..end)?;
    let mut out = Vec::with_capacity(word_count);
    for chunk in slice.as_chunks::<4>().0 {
        out.push(u32::from_le_bytes(*chunk));
    }
    Some(out)
}

/// Read the `G3ES` blob back with no help from [`build`] and assert every invariant
/// the renderer relies on. Never panics on truncated or malformed bytes.
pub(crate) fn parse_and_assert(data: &[u8]) -> Result<SheetInfo, String> {
    let mut fail: Vec<String> = Vec::new();
    let mut check = |cond: bool, msg: String| {
        if !cond {
            fail.push(msg);
        }
    };

    let Some(hdr) = read_u32_slice(data, 0, HEADER_WORDS) else {
        return Err(format!(
            "FAIL  emoji-sheet.bin structure:\n        truncated header ({} bytes, expected >= {})\n",
            data.len(),
            HEADER_WORDS * 4
        ));
    };

    check(hdr[0] == MAGIC, "bad magic".to_string());
    check(hdr[1] == VERSION, "bad version".to_string());
    check(
        hdr[2] == (HEADER_WORDS * 4) as u32,
        "bad header size".to_string(),
    );

    let (cw, ch, n) = (hdr[3], hdr[4], hdr[5]);
    let (cols, rows, layers, lw, lh) = (hdr[6], hdr[7], hdr[8], hdr[9], hdr[10]);
    let (n_cp, n_seq, seq_max, png_start, png_len) = (hdr[21], hdr[22], hdr[23], hdr[24], hdr[25]);

    let cols_cw = cols.checked_mul(cw);
    let rows_ch = rows.checked_mul(ch);
    check(
        cw > 0 && ch > 0 && cols > 0 && rows > 0 && layers > 0,
        "zero cell or layer dimension".to_string(),
    );
    check(
        cols_cw.is_some_and(|w| lw >= w && lw - w < LAYER_W_ALIGN_PX) && rows_ch == Some(lh),
        "layer geometry disagrees with its factors".to_string(),
    );
    check(
        lw.is_multiple_of(LAYER_W_ALIGN_PX),
        format!("layer width is not a multiple of {LAYER_W_ALIGN_PX} px (upload pitch alignment)"),
    );
    check(
        lw <= MAX_LAYER_PX && lh <= MAX_LAYER_PX,
        format!("a layer exceeds {MAX_LAYER_PX} px"),
    );
    let cap_all = u64::from(cols) * u64::from(rows) * u64::from(layers);
    let cap_prev = u64::from(cols) * u64::from(rows) * u64::from(layers.saturating_sub(1));
    check(
        cap_all >= u64::from(n),
        "layers cannot hold every cell".to_string(),
    );
    check(
        layers == 0 || cap_prev < u64::from(n),
        "a whole layer would be empty".to_string(),
    );
    check(
        seq_max == SEQ_MAX as u32,
        "sequence stride disagrees with this reader".to_string(),
    );
    check(
        (png_start as usize).checked_add(png_len as usize) == Some(data.len()),
        "PNG blob does not end the file".to_string(),
    );

    let n_usize = n as usize;
    let n_cp_usize = n_cp as usize;
    let n_seq_usize = n_seq as usize;

    let mut at = HEADER_WORDS * 4;
    let Some(cells) = n_usize
        .checked_mul(CELL_STRIDE)
        .and_then(|wc| read_u32_slice(data, at, wc))
    else {
        fail.push("cell table truncated or out of bounds".to_string());
        return Err(format_failures(&fail));
    };
    at += cells.len() * 4;

    let Some(cps) = n_cp_usize
        .checked_mul(CP_STRIDE)
        .and_then(|wc| read_u32_slice(data, at, wc))
    else {
        fail.push("codepoint table truncated or out of bounds".to_string());
        return Err(format_failures(&fail));
    };
    at += cps.len() * 4;

    let Some(seqs) = n_seq_usize
        .checked_mul(SEQ_STRIDE)
        .and_then(|wc| read_u32_slice(data, at, wc))
    else {
        fail.push("sequence table truncated or out of bounds".to_string());
        return Err(format_failures(&fail));
    };
    at += seqs.len() * 4;

    let Some(name_off) = n_usize
        .checked_add(1)
        .and_then(|wc| read_u32_slice(data, at, wc))
    else {
        fail.push("name offset table truncated or out of bounds".to_string());
        return Err(format_failures(&fail));
    };
    at += name_off.len() * 4;

    let name_blob_len = *name_off.last().unwrap_or(&0) as usize;
    let Some(name_blob) = at
        .checked_add(name_blob_len)
        .and_then(|end| data.get(at..end))
    else {
        fail.push("name blob truncated or out of bounds".to_string());
        return Err(format_failures(&fail));
    };
    check(
        at.checked_add(name_blob_len.next_multiple_of(4)) == Some(png_start as usize),
        "PNG blob start disagrees with padded name table end".to_string(),
    );

    let Some(png) = data.get(png_start as usize..) else {
        fail.push("png_start is outside the file".to_string());
        return Err(format_failures(&fail));
    };

    let mut glyph_of_cell: HashMap<u32, usize> = HashMap::with_capacity(n_usize);
    let mut seen_pos: HashSet<(u32, u32, u32)> = HashSet::with_capacity(n_usize);
    let mut last_g: Option<u32> = None;
    let mut png_len_sum: u64 = 0;

    for i in 0..n_usize {
        let base = i * CELL_STRIDE;
        let (g, layer, x, y, off, ln) = (
            cells[base],
            cells[base + 1],
            cells[base + 2],
            cells[base + 3],
            cells[base + 4],
            cells[base + 5],
        );
        check(
            last_g.is_none_or(|prev| g > prev),
            format!("cell {i}: glyph ids not strictly ascending"),
        );
        last_g = Some(g);
        check(
            layer < layers
                && x.checked_add(cw).is_some_and(|xe| xe <= lw)
                && y.checked_add(ch).is_some_and(|ye| ye <= lh),
            format!("cell {i}: outside its layer"),
        );
        check(
            cw > 0 && ch > 0 && x.is_multiple_of(cw) && y.is_multiple_of(ch),
            format!("cell {i}: not on the cell grid"),
        );
        check(
            seen_pos.insert((layer, x, y)),
            format!("cell {i}: placement collides"),
        );
        let range_ok = (off as usize)
            .checked_add(ln as usize)
            .is_some_and(|end| end <= png_len as usize && end <= png.len());
        check(range_ok, format!("cell {i}: PNG range outside the blob"));
        if range_ok {
            let p = &png[off as usize..(off as usize + ln as usize)];
            let magic_ok = p.len() >= 24 && p[..8] == PNG_MAGIC;
            check(magic_ok, format!("cell {i}: not a PNG"));
            if magic_ok {
                let pw = u32::from_be_bytes([p[16], p[17], p[18], p[19]]);
                let ph = u32::from_be_bytes([p[20], p[21], p[22], p[23]]);
                check(
                    (pw, ph) == (cw, ch),
                    format!("cell {i}: PNG is not {cw}x{ch}"),
                );
            }
        }
        check(
            name_off[i] < name_off[i + 1] && (name_off[i + 1] as usize) <= name_blob.len(),
            format!("cell {i}: bad name span"),
        );
        png_len_sum += u64::from(ln);
        glyph_of_cell.insert(g, i);
    }
    check(
        png_len_sum == u64::from(png_len),
        "cell PNG lengths do not sum to the blob".to_string(),
    );

    let num_glyphs = hdr[20];
    let mut last_cp: Option<u32> = None;
    let mut single = 0usize;
    for i in 0..n_cp_usize {
        let (cp, g) = (cps[i * 2], cps[i * 2 + 1]);
        check(
            last_cp.is_none_or(|prev| cp > prev),
            "codepoints not strictly ascending".to_string(),
        );
        last_cp = Some(cp);
        check(
            g < num_glyphs,
            format!("codepoint U+{cp:04X}: glyph {g} out of range"),
        );
        if glyph_of_cell.contains_key(&g) {
            single += 1;
        }
    }

    let mut last_seq: Vec<u32> = Vec::new();
    for i in 0..n_seq_usize {
        let rec = &seqs[i * SEQ_STRIDE..(i + 1) * SEQ_STRIDE];
        let (ln, g) = (rec[0], rec[1]);
        let ln_ok = (2..=seq_max).contains(&ln);
        check(ln_ok, format!("sequence {i}: length {ln}"));
        if ln_ok {
            let ln_u = ln as usize;
            let cpl = &rec[2..2 + ln_u];
            check(
                rec[2 + ln_u..].iter().all(|&v| v == 0),
                format!("sequence {i}: padding not zero"),
            );
            check(
                cpl > last_seq.as_slice(),
                format!("sequence {i}: not sorted"),
            );
            last_seq.clear();
            last_seq.extend_from_slice(cpl);
        }
        check(
            glyph_of_cell.contains_key(&g),
            format!("sequence {i}: target glyph {g} has no cell"),
        );
    }

    if !fail.is_empty() {
        return Err(format_failures(&fail));
    }

    Ok(SheetInfo {
        cells: n,
        cell: (cw, ch),
        layers,
        layer: (lw, lh),
        single,
        sequences: n_seq,
        png_bytes: png_len,
        total: data.len(),
    })
}

fn format_failures(fail: &[String]) -> String {
    let mut out = String::from("FAIL  emoji-sheet.bin structure:\n");
    for msg in fail.iter().take(12) {
        out.push_str("        ");
        out.push_str(msg);
        out.push('\n');
    }
    out
}

/// Core generate-or-check worker, parameterized on paths so tests never mutate committed assets.
pub(crate) fn run_sheet_with_paths(
    font_path: &Path,
    out_path: &Path,
    check_only: bool,
) -> Result<String, String> {
    let ef = font::load(font_path)?;
    let data = build(&ef)?;
    let info = parse_and_assert(&data)?;
    let summary = format!(
        "emoji-sheet.bin: {} cells of {}x{} in {} layer(s) of {}x{}; \
         {} single-codepoint, {} sequences; {} PNG bytes, {} total",
        info.cells,
        info.cell.0,
        info.cell.1,
        info.layers,
        info.layer.0,
        info.layer.1,
        info.single,
        info.sequences,
        fmt_commas(u64::from(info.png_bytes)),
        fmt_commas(info.total as u64),
    );
    let root = crate::paths::root();
    let display_out = out_path
        .strip_prefix(&root)
        .unwrap_or(out_path)
        .display()
        .to_string();
    if check_only {
        if !out_path.exists() {
            return Err(format!(
                "FAIL  {display_out} is missing — regenerate emoji-sheet.bin"
            ));
        }
        let on_disk = fs::read(out_path).map_err(|e| format!("{}: {e}", out_path.display()))?;
        if on_disk != data {
            return Err(format!(
                "FAIL  {display_out} differs from a fresh bake ({} bytes on disk, {} rebuilt) — \
                 the font, the generator or the committed file moved",
                fmt_commas(on_disk.len() as u64),
                fmt_commas(data.len() as u64),
            ));
        }
        Ok(format!(
            "[check] {summary} — BYTE-IDENTICAL to the committed file"
        ))
    } else {
        atomic_write(out_path, &data)?;
        Ok(format!("[write] {summary}"))
    }
}

/// CLI entrypoint for generating or checking `emoji-sheet.bin`.
pub(crate) fn run_emoji_sheet(args: &EmojiSheetArgs) -> ExitCode {
    let font_path = args.font.clone().unwrap_or_else(font::default_font_path);
    let out_path = args.output.clone().unwrap_or_else(default_sheet_path);
    match run_sheet_with_paths(&font_path, &out_path, args.check) {
        Ok(msg) => {
            println!("{msg}");
            ExitCode::SUCCESS
        }
        Err(msg) => {
            eprintln!("{msg}");
            ExitCode::from(1)
        }
    }
}
