//! Pure-Rust OpenType `CBDT`/`CBLC`/`GSUB`/`cmap`/`post` walker for colour-emoji fonts.
//!
//! Port of `tools/emoji_font.py` using `read-fonts` (zero `unsafe`, zero Python).
//! Walks the vendored `NotoColorEmoji.ttf` into deterministic plain data consumed
//! by both [`crate::emoji::inventory`] and [`crate::emoji::sheet`].
//!
//! PNG payloads are copied verbatim from CBDT format 17 records — nothing is decoded,
//! resampled, or re-encoded — so the baked `emoji-sheet.bin` is byte-identical across
//! platforms and matches the former Python `fontTools` pipeline byte-for-byte.

use read_fonts::tables::bitmap::{
    BitmapContent, BitmapDataFormat, BitmapLocation, BitmapMetrics, IndexSubtable,
};
use read_fonts::tables::cmap::{Cmap, CmapSubtable};
use read_fonts::tables::gsub::SubstitutionSubtables;
use read_fonts::tables::name::Encoding as NameEncoding;
use read_fonts::types::{GlyphId16, NameId};
use read_fonts::{FontRef, TableProvider};
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::fs;
use std::path::{Path, PathBuf};

/// PNG file signature (`\x89PNG\r\n\x1a\n`).
pub(crate) const PNG_MAGIC: [u8; 8] = *b"\x89PNG\r\n\x1a\n";

/// Default path to the vendored Noto Color Emoji font.
pub(crate) fn default_font_path() -> PathBuf {
    crate::paths::root().join("tools/vendor/third-party/noto-emoji/NotoColorEmoji.ttf")
}

/// Subset of the Adobe Glyph List (AGL) used by `fontTools`'s `post` v3.0 glyph-name
/// synthesis (`TTFont._makeGlyphName`) for every BMP codepoint present in Noto Color Emoji
/// (27 bitmap-cell names plus `U+0020` `"space"`). Sorted by Unicode scalar value for
/// binary search.
const AGL_NAMES: &[(u32, &str)] = &[
    (0x0020, "space"),
    (0x0023, "numbersign"),
    (0x002A, "asterisk"),
    (0x0030, "zero"),
    (0x0031, "one"),
    (0x0032, "two"),
    (0x0033, "three"),
    (0x0034, "four"),
    (0x0035, "five"),
    (0x0036, "six"),
    (0x0037, "seven"),
    (0x0038, "eight"),
    (0x0039, "nine"),
    (0x00A9, "copyright"),
    (0x00AE, "registered"),
    (0x203C, "exclamdbl"),
    (0x2122, "trademark"),
    (0x2194, "arrowboth"),
    (0x2195, "arrowupdn"),
    (0x25AA, "H18543"),
    (0x25AB, "H18551"),
    (0x263A, "smileface"),
    (0x2640, "female"),
    (0x2642, "male"),
    (0x2660, "spade"),
    (0x2663, "club"),
    (0x2665, "heart"),
    (0x2666, "diamond"),
];

/// `fontTools`'s `cmap.getBestCmap()` `(platformID, platEncID)` preference order
/// (matches HarfBuzz: largest-repertoire first, Windows before Unicode).
const BEST_CMAP_PREFERENCES: &[(u16, u16)] = &[
    (3, 10), // Windows Unicode full repertoire
    (0, 6),  // Unicode full repertoire (format 13)
    (0, 4),  // Unicode 2.0 full repertoire
    (3, 1),  // Windows Unicode BMP
    (0, 3),  // Unicode 2.0 BMP
    (0, 2),  // Unicode ISO/IEC 10646
    (0, 1),  // Unicode 1.1
    (0, 0),  // Unicode 1.0
];

/// One bitmap glyph: the font's glyph id, its verbatim PNG bytes, and the strike's
/// small metrics for it (pixels at the strike's ppem).
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Cell {
    pub(crate) glyph_id: u32,
    pub(crate) name: String,
    pub(crate) png: Vec<u8>,
    pub(crate) width: u32,
    pub(crate) height: u32,
    pub(crate) bearing_x: i32,
    pub(crate) bearing_y: i32,
    pub(crate) advance: u32,
}

impl Cell {
    /// `(width, height)` from the PNG IHDR chunk — the pixel size of the image itself.
    pub(crate) fn png_size(&self) -> Result<(u32, u32), String> {
        if self.png.len() < 24 || self.png[..8] != PNG_MAGIC {
            return Err(format!(
                "glyph {} ({}): not a PNG",
                self.glyph_id, self.name
            ));
        }
        let w = u32::from_be_bytes([self.png[16], self.png[17], self.png[18], self.png[19]]);
        let h = u32::from_be_bytes([self.png[20], self.png[21], self.png[22], self.png[23]]);
        Ok((w, h))
    }
}

/// One GSUB ligature rule: this codepoint sequence shapes to `glyph_id`.
/// `codepoints` holds the full sequence (first component + remaining components).
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Ligature {
    pub(crate) codepoints: Vec<u32>,
    pub(crate) glyph_id: u32,
}

/// Deterministic walk of a colour-emoji `CBDT`/`CBLC` TrueType font.
#[derive(Clone, Debug)]
pub(crate) struct EmojiFont {
    pub(crate) path: PathBuf,
    pub(crate) sha256: String,
    pub(crate) version: String,
    pub(crate) upem: u32,
    pub(crate) ascender: i32,
    pub(crate) descender: i32,
    pub(crate) num_glyphs: u32,
    pub(crate) ppem: u32,
    pub(crate) strike_ascender: i32,
    pub(crate) strike_descender: i32,
    pub(crate) glyph_order: Vec<String>,
    /// Glyph id -> bitmap cell (sorted by glyph id, only glyphs with a bitmap).
    pub(crate) cells: BTreeMap<u32, Cell>,
    /// Codepoint -> glyph id (sorted by codepoint, every best-cmap entry).
    pub(crate) cmap: BTreeMap<u32, u32>,
    /// GSUB ligature rules sorted lexicographically by component codepoint sequence.
    pub(crate) ligatures: Vec<Ligature>,
}

impl EmojiFont {
    /// `codepoint -> glyph_id` for codepoints whose glyph has a bitmap.
    pub(crate) fn single_codepoint_cells(&self) -> BTreeMap<u32, u32> {
        self.cmap
            .iter()
            .filter(|(_, g)| self.cells.contains_key(g))
            .map(|(&cp, &g)| (cp, g))
            .collect()
    }

    /// Glyph ids with a bitmap that no single codepoint in `cmap` reaches.
    pub(crate) fn sequence_only_cells(&self) -> BTreeSet<u32> {
        let single: BTreeSet<u32> = self.cmap.values().copied().collect();
        self.cells
            .keys()
            .copied()
            .filter(|g| !single.contains(g))
            .collect()
    }
}

/// Format a byte slice as lowercase hexadecimal.
pub(crate) fn hex_lower(bytes: &[u8]) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut out = String::with_capacity(bytes.len() * 2);
    for &b in bytes {
        out.push(HEX[(b >> 4) as usize] as char);
        out.push(HEX[(b & 0x0f) as usize] as char);
    }
    out
}

/// Synthesize a `fontTools`-compatible glyph name for a Unicode codepoint
/// (`TTFont._makeGlyphName`): AGL name if known, else `uniXXXX` (BMP), else `uXXXXX`.
pub(crate) fn make_glyph_name(cp: u32) -> String {
    if let Ok(idx) = AGL_NAMES.binary_search_by_key(&cp, |&(code, _)| code) {
        AGL_NAMES[idx].1.to_string()
    } else if cp <= 0xFFFF {
        format!("uni{cp:04X}")
    } else {
        format!("u{cp:X}")
    }
}

/// Collect `(codepoint, glyph_id)` pairs from one `cmap` subtable (handling Format 0/4/6/10/12/13
/// and treating Format 14 UVS subtables as empty, matching `fontTools`). Drops `.notdef` (gid 0)
/// like `fontTools` and fails loud if a subtable references a glyph id `>= num_glyphs`.
fn collect_cmap_subtable(
    subtable: &CmapSubtable<'_>,
    num_glyphs: u32,
    font_name: &str,
    mut sink: impl FnMut(u32, u32),
) -> Result<(), String> {
    match subtable {
        CmapSubtable::Format0(st) => {
            for (cp, &gid) in st.glyph_id_array().iter().enumerate() {
                let g = u32::from(gid);
                if g == 0 {
                    continue;
                }
                if g >= num_glyphs {
                    return Err(format!(
                        "{font_name}: cmap maps U+{cp:04X} to out-of-range glyph id {g} (num_glyphs={num_glyphs})"
                    ));
                }
                sink(cp as u32, g);
            }
        }
        CmapSubtable::Format14(_) => {
            // Unicode Variation Sequences subtable: carries selector records, not
            // scalar codepoint -> glyph mappings (`fontTools` leaves `.cmap == {}`).
        }
        other => {
            for (cp, gid) in other.iter() {
                let g = gid.to_u32();
                if g == 0 {
                    continue;
                }
                if g >= num_glyphs {
                    return Err(format!(
                        "{font_name}: cmap maps U+{cp:04X} to out-of-range glyph id {g} (num_glyphs={num_glyphs})"
                    ));
                }
                sink(cp, g);
            }
        }
    }
    Ok(())
}

/// Check whether a `cmap` encoding record is a Unicode subtable (`CmapSubtable.isUnicode()` in
/// `fontTools`: platform 0, or Windows platform 3 with encoding 0, 1, or 10).
fn is_unicode_cmap_record(platform_id: u16, encoding_id: u16) -> bool {
    platform_id == 0 || (platform_id == 3 && matches!(encoding_id, 0 | 1 | 10))
}

/// Mirror `fontTools`'s `TTFont.getGlyphOrder()` + `_getGlyphNamesFromCmap()`:
/// use explicit `post` v1.0/v2.0 names when complete, otherwise synthesize names
/// for `post` v3.0 (or missing/short `post`) from Unicode `cmap` subtables + AGL.
fn build_glyph_order(
    font: &FontRef<'_>,
    cmap: &Cmap<'_>,
    num_glyphs: u32,
    font_name: &str,
) -> Result<Vec<String>, String> {
    let n = num_glyphs as usize;
    if let Ok(post) = font.post() {
        if post.num_names() >= n {
            return Ok((0..n)
                .map(|i| {
                    u16::try_from(i)
                        .ok()
                        .and_then(|gid| post.glyph_name(GlyphId16::new(gid)))
                        .map(str::to_string)
                        .unwrap_or_else(|| format!("glyph{i:05}"))
                })
                .collect());
        }
    }

    let mut reverse_cmap: BTreeMap<u32, u32> = BTreeMap::new();
    let cmap_data = cmap.offset_data();
    for rec in cmap.encoding_records() {
        let pid = rec.platform_id() as u16;
        let eid = rec.encoding_id();
        if !is_unicode_cmap_record(pid, eid) {
            continue;
        }
        if let Ok(subtable) = rec.subtable(cmap_data) {
            collect_cmap_subtable(&subtable, num_glyphs, font_name, |cp, gid| {
                reverse_cmap
                    .entry(gid)
                    .and_modify(|prev| *prev = (*prev).min(cp))
                    .or_insert(cp);
            })?;
        }
    }

    Ok(synthesize_glyph_order_from_reverse_cmap(
        num_glyphs,
        &reverse_cmap,
    ))
}

/// Pure helper for `post` v3.0 glyph-name synthesis from a `glyph_id -> lowest_codepoint` map.
pub(crate) fn synthesize_glyph_order_from_reverse_cmap(
    num_glyphs: u32,
    reverse_cmap: &BTreeMap<u32, u32>,
) -> Vec<String> {
    let n = num_glyphs as usize;
    let mut order: Vec<String> = (0..n)
        .map(|i| {
            if i == 0 {
                ".notdef".to_string()
            } else {
                format!("glyph{i:05}")
            }
        })
        .collect();
    let mut use_count: HashMap<String, usize> = HashMap::new();
    for (i, slot) in order.iter_mut().enumerate() {
        if let Some(&cp) = reverse_cmap.get(&(i as u32)) {
            let base = make_glyph_name(cp);
            let count = use_count
                .entry(base.clone())
                .and_modify(|c| *c += 1)
                .or_insert(1);
            *slot = if *count > 1 {
                format!("{base}.alt{}", *count - 1)
            } else {
                base
            };
        }
    }
    order
}

/// Mirror `fontTools`'s `cmap.getBestCmap()`.
fn read_best_cmap(
    cmap: &Cmap<'_>,
    num_glyphs: u32,
    font_name: &str,
) -> Result<BTreeMap<u32, u32>, String> {
    let offset_data = cmap.offset_data();
    let records = cmap.encoding_records();
    for &(want_pid, want_eid) in BEST_CMAP_PREFERENCES {
        for rec in records {
            if rec.platform_id() as u16 != want_pid || rec.encoding_id() != want_eid {
                continue;
            }
            if let Ok(subtable) = rec.subtable(offset_data) {
                if matches!(subtable, CmapSubtable::Format14(_)) {
                    continue;
                }
                let mut out = BTreeMap::new();
                collect_cmap_subtable(&subtable, num_glyphs, font_name, |cp, gid| {
                    out.insert(cp, gid);
                })?;
                return Ok(out);
            }
        }
    }
    Err(format!("{font_name}: no Unicode cmap subtable found"))
}

/// Mirror `fontTools`'s `name.getDebugName(nameID)`.
fn read_debug_name(font: &FontRef<'_>, target_id: NameId) -> String {
    let Ok(name) = font.name() else {
        return String::new();
    };
    let string_data = name.string_data();
    let mut english: Option<String> = None;
    let mut mac_english: Option<String> = None;
    let mut some_name: Option<String> = None;

    for rec in name.name_record() {
        if rec.name_id() != target_id {
            continue;
        }
        if NameEncoding::new(rec.platform_id(), rec.encoding_id()) == NameEncoding::Unknown {
            continue;
        }
        let Ok(decoded) = rec.string(string_data) else {
            continue;
        };
        let s: String = decoded.chars().collect();
        some_name = Some(s.clone());
        if rec.platform_id() == 3 && rec.language_id() == 0x0409 {
            english = Some(s);
            break;
        }
        if rec.platform_id() == 1 && rec.language_id() == 0 && mac_english.is_none() {
            mac_english = Some(s);
        }
    }
    english.or(mac_english).or(some_name).unwrap_or_default()
}

/// Walk the single CBLC strike + CBDT table into `glyph_id -> Cell` (format 17 only).
fn read_cbdt_cells(
    font: &FontRef<'_>,
    glyph_order: &[String],
    font_name: &str,
) -> Result<(u32, i32, i32, BTreeMap<u32, Cell>), String> {
    let cblc = font
        .cblc()
        .map_err(|e| format!("{font_name}: missing or unreadable CBLC table: {e}"))?;
    let cbdt = font
        .cbdt()
        .map_err(|e| format!("{font_name}: missing or unreadable CBDT table: {e}"))?;
    let strikes = cblc.bitmap_sizes();
    if strikes.len() != 1 {
        return Err(format!(
            "{font_name}: expected exactly one CBLC strike, found {} — \
             the sheet format assumes one ppem; teach it strikes before baking this font",
            strikes.len()
        ));
    }
    let bst = &strikes[0];
    let ppem = u32::from(bst.ppem_x());
    let strike_ascender = i32::from(bst.hori().ascender());
    let strike_descender = i32::from(bst.hori().descender());
    let bit_depth = bst.bit_depth();

    let subtable_list = bst
        .index_subtable_list(cblc.offset_data())
        .map_err(|e| format!("{font_name}: unreadable CBLC indexSubtableList: {e}"))?;

    let mut cells = BTreeMap::new();
    for rec in subtable_list.index_subtable_records() {
        let first_gid = rec.first_glyph_index().to_u32();
        let last_gid = rec.last_glyph_index().to_u32();
        let range_len = last_gid.checked_sub(first_gid).ok_or_else(|| {
            format!("{font_name}: CBLC subtable has inverted glyph range {first_gid}..={last_gid}")
        })? as usize
            + 1;
        let subtable = rec
            .index_subtable(subtable_list.offset_data())
            .map_err(|e| {
                format!(
                    "{font_name}: unreadable CBLC indexSubtable ({first_gid}..={last_gid}): {e}"
                )
            })?;

        let mut locations: Vec<(u32, BitmapLocation)> = Vec::new();
        match &subtable {
            IndexSubtable::Format1(st) => {
                let base = st.image_data_offset() as usize;
                let fmt = st.image_format();
                let offs = st.sbit_offsets();
                for i in 0..range_len {
                    let Some(s) = offs.get(i).map(|v| v.get() as usize) else {
                        return Err(format!("{font_name}: CBLC format 1 offset out of bounds"));
                    };
                    let Some(e) = offs.get(i + 1).map(|v| v.get() as usize) else {
                        return Err(format!(
                            "{font_name}: CBLC format 1 end offset out of bounds"
                        ));
                    };
                    if e < s {
                        return Err(format!("{font_name}: CBLC format 1 negative glyph span"));
                    }
                    if e == s {
                        continue;
                    }
                    locations.push((
                        first_gid + i as u32,
                        BitmapLocation {
                            format: fmt,
                            data_offset: base + s,
                            data_size: e - s,
                            bit_depth,
                            metrics: None,
                        },
                    ));
                }
            }
            IndexSubtable::Format2(st) => {
                let base = st.image_data_offset() as usize;
                let fmt = st.image_format();
                let size = st.image_size() as usize;
                let big = st.big_metrics().first().copied();
                for i in 0..range_len {
                    if size == 0 {
                        continue;
                    }
                    locations.push((
                        first_gid + i as u32,
                        BitmapLocation {
                            format: fmt,
                            data_offset: base + i * size,
                            data_size: size,
                            bit_depth,
                            metrics: big,
                        },
                    ));
                }
            }
            IndexSubtable::Format3(st) => {
                let base = st.image_data_offset() as usize;
                let fmt = st.image_format();
                let offs = st.sbit_offsets();
                for i in 0..range_len {
                    let Some(s) = offs.get(i).map(|v| usize::from(v.get())) else {
                        return Err(format!("{font_name}: CBLC format 3 offset out of bounds"));
                    };
                    let Some(e) = offs.get(i + 1).map(|v| usize::from(v.get())) else {
                        return Err(format!(
                            "{font_name}: CBLC format 3 end offset out of bounds"
                        ));
                    };
                    if e < s {
                        return Err(format!("{font_name}: CBLC format 3 negative glyph span"));
                    }
                    if e == s {
                        continue;
                    }
                    locations.push((
                        first_gid + i as u32,
                        BitmapLocation {
                            format: fmt,
                            data_offset: base + s,
                            data_size: e - s,
                            bit_depth,
                            metrics: None,
                        },
                    ));
                }
            }
            IndexSubtable::Format4(st) => {
                let base = st.image_data_offset() as usize;
                let fmt = st.image_format();
                let arr = st.glyph_array();
                let count = st.num_glyphs() as usize;
                for i in 0..count {
                    let Some(cur) = arr.get(i) else {
                        return Err(format!("{font_name}: CBLC format 4 entry out of bounds"));
                    };
                    let Some(next) = arr.get(i + 1) else {
                        return Err(format!("{font_name}: CBLC format 4 sentinel out of bounds"));
                    };
                    let s = usize::from(cur.sbit_offset());
                    let e = usize::from(next.sbit_offset());
                    if e < s {
                        return Err(format!("{font_name}: CBLC format 4 negative glyph span"));
                    }
                    if e == s {
                        continue;
                    }
                    locations.push((
                        cur.glyph_id().to_u32(),
                        BitmapLocation {
                            format: fmt,
                            data_offset: base + s,
                            data_size: e - s,
                            bit_depth,
                            metrics: None,
                        },
                    ));
                }
            }
            IndexSubtable::Format5(st) => {
                let base = st.image_data_offset() as usize;
                let fmt = st.image_format();
                let size = st.image_size() as usize;
                let big = st.big_metrics().first().copied();
                for (i, gid_be) in st.glyph_array().iter().enumerate() {
                    if size == 0 {
                        continue;
                    }
                    locations.push((
                        gid_be.get().to_u32(),
                        BitmapLocation {
                            format: fmt,
                            data_offset: base + i * size,
                            data_size: size,
                            bit_depth,
                            metrics: big,
                        },
                    ));
                }
            }
        }

        for (gid, loc) in locations {
            let name = glyph_order.get(gid as usize).cloned().ok_or_else(|| {
                format!(
                    "{font_name}: CBLC references out-of-range glyph id {gid} (num_glyphs={})",
                    glyph_order.len()
                )
            })?;
            if loc.format != 17 {
                return Err(format!(
                    "{font_name}: glyph {name} is CBDT format {}; only 17 \
                     (small metrics + PNG) is handled — a different format is a different sheet",
                    loc.format
                ));
            }
            let bdata = cbdt.data(&loc).map_err(|e| {
                format!("{font_name}: CBDT decode failed for glyph {gid} ({name}): {e}")
            })?;
            let BitmapMetrics::Small(m) = bdata.metrics else {
                return Err(format!(
                    "{font_name}: glyph {name} format 17 did not yield SmallGlyphMetrics"
                ));
            };
            let BitmapContent::Data(BitmapDataFormat::Png, png) = bdata.content else {
                return Err(format!(
                    "{font_name}: glyph {name} format 17 did not yield PNG payload"
                ));
            };
            cells.insert(
                gid,
                Cell {
                    glyph_id: gid,
                    name,
                    png: png.to_vec(),
                    width: u32::from(m.width()),
                    height: u32::from(m.height()),
                    bearing_x: i32::from(m.bearing_x()),
                    bearing_y: i32::from(m.bearing_y()),
                    advance: u32::from(m.advance()),
                },
            );
        }
    }

    Ok((ppem, strike_ascender, strike_descender, cells))
}

/// Walk `GSUB` (including Extension type 7 lookups) for every `LigatureSubst` rule,
/// mapping component glyph ids to their lowest `cmap` codepoint and sorting by sequence.
fn read_gsub_ligatures(
    font: &FontRef<'_>,
    cmap: &BTreeMap<u32, u32>,
    font_name: &str,
) -> Result<Vec<Ligature>, String> {
    let mut inverse: BTreeMap<u32, u32> = BTreeMap::new();
    for (&cp, &gid) in cmap {
        inverse.entry(gid).or_insert(cp);
    }

    let gsub = font
        .gsub()
        .map_err(|e| format!("{font_name}: missing or unreadable GSUB table: {e}"))?;
    let lookup_list = gsub
        .lookup_list()
        .map_err(|e| format!("{font_name}: unreadable GSUB LookupList: {e}"))?;

    let mut ligs = Vec::new();
    for lookup_res in lookup_list.lookups().iter() {
        let lookup = lookup_res.map_err(|e| format!("{font_name}: unreadable GSUB lookup: {e}"))?;
        let subtables = lookup
            .subtables()
            .map_err(|e| format!("{font_name}: unreadable GSUB subtables: {e}"))?;
        let SubstitutionSubtables::Ligature(lig_subtables) = subtables else {
            continue;
        };
        for st_res in lig_subtables.iter() {
            let st = st_res
                .map_err(|e| format!("{font_name}: unreadable GSUB LigatureSubst subtable: {e}"))?;
            let coverage = st
                .coverage()
                .map_err(|e| format!("{font_name}: unreadable GSUB LigatureSubst coverage: {e}"))?;
            let lig_sets = st.ligature_sets();
            for (cov_idx, first_gid) in coverage.iter().enumerate() {
                let lig_set = lig_sets.get(cov_idx).map_err(|e| {
                    format!("{font_name}: unreadable GSUB LigatureSet at index {cov_idx}: {e}")
                })?;
                for lig_res in lig_set.ligatures().iter() {
                    let lig = lig_res
                        .map_err(|e| format!("{font_name}: unreadable GSUB Ligature: {e}"))?;
                    let mut cps = Vec::with_capacity(1 + lig.component_glyph_ids().len());
                    let first_u32 = first_gid.to_u32();
                    let Some(&first_cp) = inverse.get(&first_u32) else {
                        return Err(format!(
                            "{font_name}: ligature component {first_u32} has no codepoint; \
                             every component of an emoji sequence must be a codepoint"
                        ));
                    };
                    cps.push(first_cp);
                    for comp_be in lig.component_glyph_ids() {
                        let comp_u32 = comp_be.get().to_u32();
                        let Some(&comp_cp) = inverse.get(&comp_u32) else {
                            return Err(format!(
                                "{font_name}: ligature component {comp_u32} has no codepoint; \
                                 every component of an emoji sequence must be a codepoint"
                            ));
                        };
                        cps.push(comp_cp);
                    }
                    ligs.push(Ligature {
                        codepoints: cps,
                        glyph_id: lig.ligature_glyph().to_u32(),
                    });
                }
            }
        }
    }

    ligs.sort_by(|a, b| a.codepoints.cmp(&b.codepoints));
    Ok(ligs)
}

/// Load and walk a colour-emoji font from disk.
pub(crate) fn load(path: &Path) -> Result<EmojiFont, String> {
    let data = fs::read(path).map_err(|e| format!("{}: {e}", path.display()))?;
    load_from_bytes(path.to_path_buf(), &data)
}

/// Load and walk a colour-emoji font from an in-memory buffer.
pub(crate) fn load_from_bytes(path: PathBuf, data: &[u8]) -> Result<EmojiFont, String> {
    let font_name = path
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or("<font>")
        .to_string();

    let digest = Sha256::digest(data);
    let sha256 = hex_lower(&digest);

    let font =
        FontRef::new(data).map_err(|e| format!("{font_name}: invalid OpenType font: {e}"))?;
    let head = font
        .head()
        .map_err(|e| format!("{font_name}: missing or unreadable head table: {e}"))?;
    let hhea = font
        .hhea()
        .map_err(|e| format!("{font_name}: missing or unreadable hhea table: {e}"))?;
    let maxp = font
        .maxp()
        .map_err(|e| format!("{font_name}: missing or unreadable maxp table: {e}"))?;
    let cmap_table = font
        .cmap()
        .map_err(|e| format!("{font_name}: missing or unreadable cmap table: {e}"))?;

    let num_glyphs = u32::from(maxp.num_glyphs());
    let glyph_order = build_glyph_order(&font, &cmap_table, num_glyphs, &font_name)?;
    let cmap = read_best_cmap(&cmap_table, num_glyphs, &font_name)?;
    let (ppem, strike_ascender, strike_descender, cells) =
        read_cbdt_cells(&font, &glyph_order, &font_name)?;
    let ligatures = read_gsub_ligatures(&font, &cmap, &font_name)?;
    let version = read_debug_name(&font, NameId::VERSION_STRING);

    Ok(EmojiFont {
        path,
        sha256,
        version,
        upem: u32::from(head.units_per_em()),
        ascender: i32::from(hhea.ascender().to_i16()),
        descender: i32::from(hhea.descender().to_i16()),
        num_glyphs,
        ppem,
        strike_ascender,
        strike_descender,
        glyph_order,
        cells,
        cmap,
        ligatures,
    })
}
