//! Pure-Rust ports of `tools/check_atlas.py` (`atlas-tables`) and
//! `tools/verify_atlas.py` (`atlas-verify`).
//!
//! - `atlas-tables`: checks `codepoints.bin` against `glyphs.bin`, all pinned
//!   codepoint/sequence lookups, and every entry's em-height & missing-block
//!   invariant. Emits `ATLAS TABLES OK` on success.
//! - `atlas-verify`: full structural and cross-file verification of
//!   `curves.bin`, `glyphmap.bin`, `glyphs.bin`, `codepoints.bin`,
//!   `cluster-classes.bin`, and `emoji-sheet.bin`. Emits `VERIFY OK` on success.

use std::fs;
use std::path::{Path, PathBuf};
use std::process::ExitCode;

use clap::Args;

use crate::paths::root as workspace_root;

/// CLI flags for `atlas-tables` (replacing `tools/check_atlas.py`).
#[derive(Args, Debug, Clone)]
pub(crate) struct AtlasTablesArgs {
    /// Atlas directory (default: `<repo>/assets/atlas`).
    #[arg(value_name = "ATLAS_DIR")]
    pub atlas_dir: Option<PathBuf>,
}

/// CLI flags for `atlas-verify` (replacing `tools/verify_atlas.py [assets/atlas]`).
#[derive(Args, Debug, Clone)]
pub(crate) struct AtlasVerifyArgs {
    /// Atlas directory (default: `<repo>/assets/atlas`).
    #[arg(value_name = "ATLAS_DIR")]
    pub atlas_dir: Option<PathBuf>,
}

const MAGIC_CV: u32 = 0x5643_3347; // 'G3CV'
const MAGIC_GM: u32 = 0x4D47_3347; // 'G3GM'
const MAGIC_GL: u32 = 0x4C47_3347; // 'G3GL'
const MAGIC_CP: u32 = 0x5043_3347; // 'G3CP'
const MAGIC_CC: u32 = 0x4343_3347; // 'G3CC'
const MAGIC_ES: u32 = 0x5345_3347; // 'G3ES'

const CP_HEADER_WORDS: usize = 17;
const BLOCK_SHIFT: u32 = 8;
const BLOCK_MASK: usize = 0xFF;
const ENTRY_STRIDE: usize = 4;

const FLAG_MISSING: u32 = 1;
const FLAG_BITMAP: u32 = 2;
const SLOT_FLAG_BITMAP: u32 = 1;
const FONTIDX_BLANK: u32 = 0xFFFF_FFFF;
const NO_CELL: u32 = 0xFFFF_FFFF;

const FAMILY_SEQ: [u32; 5] = [0x1F468, 0x200D, 0x1F469, 0x200D, 0x1F467];
const FAMILY_SLOT_PIN: u32 = 6819;

fn read_u32_words(path: &Path) -> Result<Vec<u32>, String> {
    let raw = fs::read(path).map_err(|e| format!("{}: {e}", path.display()))?;
    let (chunks, rem) = raw.as_chunks::<4>();
    if !rem.is_empty() {
        return Err(format!(
            "{}: not a u32 array (not 4-aligned)",
            path.display()
        ));
    }
    Ok(chunks.iter().copied().map(u32::from_le_bytes).collect())
}

fn slice_range<'a>(
    words: &'a [u32],
    start: usize,
    len: usize,
    what: &str,
) -> Result<&'a [u32], String> {
    let end = start
        .checked_add(len)
        .ok_or_else(|| format!("{what}: range overflow"))?;
    words
        .get(start..end)
        .ok_or_else(|| format!("{what}: truncated (need {end} words, have {})", words.len()))
}

// ── atlas-tables (`tools/check_atlas.py`) ────────────────────────────────────

/// Summary produced by [`check_atlas_tables`] on success.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct AtlasTablesSummary {
    pub(crate) block_count: u32,
    pub(crate) seq_count: u32,
    pub(crate) slot_count: u32,
    pub(crate) block_entries: usize,
    pub(crate) lines: Vec<String>,
}

/// Port of `tools/check_atlas.py`: validate `codepoints.bin` vs `glyphs.bin`,
/// pinned lookups, and all entry invariants.
pub(crate) fn check_atlas_tables(atlas_dir: &Path) -> Result<AtlasTablesSummary, String> {
    let cp = read_u32_words(&atlas_dir.join("codepoints.bin"))?;
    if cp.len() < CP_HEADER_WORDS {
        return Err("codepoints.bin: shorter than header".to_string());
    }
    if cp[0] != MAGIC_CP {
        return Err("codepoints.bin: bad magic".to_string());
    }
    if cp[1] != 2 {
        return Err(
            "codepoints.bin: version != 2 (regenerate: node tools/export-atlas.mjs)".to_string(),
        );
    }
    let block_shift = cp[3];
    let block_index_len = cp[4] as usize;
    let block_count = cp[5];
    let entry_stride = cp[6];
    let missing_advance_fu = cp[8];
    let missing_height_fu = cp[9];
    let cp_primary_upem = cp[10];
    let seq_count = cp[12];
    let seq_max = cp[13];
    let seq_off = cp[14] as usize;
    let class_off = cp[15] as usize;
    let class_words = cp[16] as usize;

    if block_shift != BLOCK_SHIFT || entry_stride != ENTRY_STRIDE as u32 {
        return Err(format!(
            "codepoints.bin: unexpected shape (shift {block_shift}, stride {entry_stride})"
        ));
    }

    let gl = read_u32_words(&atlas_dir.join("glyphs.bin"))?;
    if gl.len() < 10 {
        return Err("glyphs.bin: shorter than header".to_string());
    }
    if gl[0] != MAGIC_GL {
        return Err("glyphs.bin: bad magic".to_string());
    }
    let gl_slot_count = gl[4];
    let gl_primary_upem = gl[5];
    let primary_advance_fu = gl[6];
    let em = gl[7];
    if gl_primary_upem != cp_primary_upem {
        return Err(format!(
            "upem mismatch: glyphs.bin {gl_primary_upem} vs codepoints.bin {cp_primary_upem}"
        ));
    }
    if missing_advance_fu != primary_advance_fu || missing_height_fu != em {
        return Err(
            "codepoints.bin missing-block metrics disagree with glyphs.bin primary metrics"
                .to_string(),
        );
    }

    let block_index = slice_range(
        &cp,
        CP_HEADER_WORDS,
        block_index_len,
        "codepoints.bin blockIndex",
    )?;
    let blocks_start = CP_HEADER_WORDS
        .checked_add(block_index_len)
        .ok_or_else(|| "codepoints.bin: blocks_start overflow".to_string())?;
    let n_entries = (block_count as usize)
        .checked_mul(1usize << block_shift)
        .and_then(|v| v.checked_mul(entry_stride as usize))
        .ok_or_else(|| "codepoints.bin: block count overflow".to_string())?;
    let blocks = match cp.get(blocks_start..blocks_start.saturating_add(n_entries)) {
        Some(b) if b.len() == n_entries => b,
        _ => {
            let have = cp.len().saturating_sub(blocks_start);
            return Err(format!(
                "codepoints.bin: truncated blocks ({have} words, want {n_entries})"
            ));
        }
    };

    if seq_off != blocks_start + n_entries {
        return Err(format!(
            "codepoints.bin: sequence section at word {seq_off}, blocks end at {}",
            blocks_start + n_entries
        ));
    }
    let seq_stride = 2usize
        .checked_add(seq_max as usize)
        .ok_or_else(|| "codepoints.bin: seq_stride overflow".to_string())?;
    let seq_len = (seq_count as usize)
        .checked_mul(seq_stride)
        .ok_or_else(|| "codepoints.bin: seq_len overflow".to_string())?;
    let seq_section = slice_range(&cp, seq_off, seq_len, "codepoints.bin v2 sequence section")
        .map_err(|_| "codepoints.bin: truncated v2 sections".to_string())?;
    let class_section = slice_range(
        &cp,
        class_off,
        class_words,
        "codepoints.bin v2 class section",
    )
    .map_err(|_| "codepoints.bin: truncated v2 sections".to_string())?;
    if class_section.first().copied() != Some(MAGIC_CC) {
        return Err("codepoints.bin: class section is not a G3CC table".to_string());
    }

    if seq_count == 0 || gl_slot_count < seq_count {
        return Err(format!(
            "codepoints.bin: invalid seq_count {seq_count} vs glyphs.bin slotCount {gl_slot_count}"
        ));
    }
    let seq_slot_base = gl_slot_count - seq_count;
    let first_seq_slot = seq_section[0];
    let last_seq_slot = seq_section[(seq_count as usize - 1) * seq_stride];
    if first_seq_slot != seq_slot_base || last_seq_slot != gl_slot_count - 1 {
        return Err(format!(
            "codepoints.bin: sequence slots [{first_seq_slot}..{last_seq_slot}] \
             disagree with glyphs.bin slotCount {gl_slot_count}"
        ));
    }

    let lookup = |codepoint: u32| -> Result<(u32, u32, u32, u32), String> {
        let blk_idx = (codepoint >> block_shift) as usize;
        let blk = *block_index.get(blk_idx).ok_or_else(|| {
            format!("codepoint U+{codepoint:04X}: block index {blk_idx} out of range")
        })? as usize;
        let e = (((blk << block_shift) | ((codepoint as usize) & BLOCK_MASK)) * ENTRY_STRIDE)
            .checked_add(blocks_start)
            .ok_or_else(|| "lookup index overflow".to_string())?;
        let slice = cp
            .get(e..e + 4)
            .ok_or_else(|| format!("codepoint U+{codepoint:04X}: block {blk} out of bounds"))?;
        Ok((slice[0], slice[1], slice[2], slice[3]))
    };

    let mut lines = Vec::new();
    lines.push("pinned codepoints:".to_string());

    let pins: [(u32, u32, u32, u32, &str); 5] = [
        (0x0041, 34, 1229, 0, "'A'         outline, one cell"),
        (0x0020, 1, 1229, 0, "' '         empty slot, one cell"),
        (0x1F400, 3839, 2458, 2, "'RAT'       bitmap, double advance"),
        (
            0x1F680,
            4759,
            2458,
            2,
            "'ROCKET'    bitmap, appended slot, double advance",
        ),
        (
            0xE0020,
            0,
            1229,
            FLAG_MISSING,
            "'TAG SPACE' missing: the shared missing block",
        ),
    ];
    for (codepoint, gid, adv_fu, flags, label) in pins {
        let got = lookup(codepoint)?;
        let want = (gid, adv_fu, em, flags);
        if got != want {
            return Err(format!(
                "{label}: got (gid, adv, height, flags) {got:?}, want {want:?}"
            ));
        }
        lines.push(format!(
            "  PASS  {label}: slot {gid}, advance {adv_fu} fu, flags {flags}"
        ));
    }

    // Family ZWJ sequence pin.
    let mut fam_slot: Option<u32> = None;
    for i in 0..(seq_count as usize) {
        let o = i * seq_stride;
        let ln = seq_section[o + 1] as usize;
        if ln == FAMILY_SEQ.len()
            && o + 2 + ln <= seq_section.len()
            && seq_section[o + 2..o + 2 + ln] == FAMILY_SEQ
        {
            fam_slot = Some(seq_section[o]);
            break;
        }
    }
    if fam_slot != Some(FAMILY_SLOT_PIN) {
        return Err(format!(
            "sequence pin: the family resolves to slot {fam_slot:?}, want {FAMILY_SLOT_PIN}"
        ));
    }
    lines.push(format!(
        "  PASS  'FAMILY'    ZWJ sequence -> slot {FAMILY_SLOT_PIN}"
    ));

    // Invariants over every entry.
    for (idx, chunk) in blocks.as_chunks::<ENTRY_STRIDE>().0.iter().enumerate() {
        if chunk[2] != em {
            return Err(format!(
                "entry {idx}: height {} fu, want the em height {em}",
                chunk[2]
            ));
        }
    }
    for (i, &b) in block_index.iter().enumerate() {
        if b >= block_count {
            return Err(format!(
                "block index {i} points at block {b} >= block_count {block_count}"
            ));
        }
        if b == 0 && i != 0 && (lookup((i as u32) << block_shift)?.3 & FLAG_MISSING) == 0 {
            return Err(format!(
                "block index {i} points at block 0 without FLAG_MISSING"
            ));
        }
    }
    let block_entries = blocks.len() / ENTRY_STRIDE;
    lines.push(format!(
        "invariants: {block_entries} entries one em tall; block 0 is the missing block"
    ));
    lines.push(format!(
        "ATLAS TABLES OK: {block_count} blocks, {seq_count} sequences, {gl_slot_count} slots"
    ));

    Ok(AtlasTablesSummary {
        block_count,
        seq_count,
        slot_count: gl_slot_count,
        block_entries,
        lines,
    })
}

/// CLI entrypoint for `atlas-tables` (`tools/check_atlas.py`).
pub(crate) fn run_atlas_tables(args: &AtlasTablesArgs) -> ExitCode {
    let dir = args
        .atlas_dir
        .clone()
        .unwrap_or_else(|| workspace_root().join("assets/atlas"));
    match check_atlas_tables(&dir) {
        Ok(summary) => {
            for line in &summary.lines {
                println!("{line}");
            }
            ExitCode::SUCCESS
        }
        Err(msg) => {
            println!("FAIL  {msg}");
            ExitCode::from(1)
        }
    }
}

// ── atlas-verify (`tools/verify_atlas.py`) ───────────────────────────────────

/// Full report returned by [`verify_atlas`] (both on pass and fail, so tests
/// can inspect every individual check result).
#[derive(Debug, Clone)]
pub(crate) struct AtlasVerifyReport {
    pub(crate) lines: Vec<String>,
    pub(crate) failures: Vec<String>,
}

struct Verifier {
    lines: Vec<String>,
    failures: Vec<String>,
}

impl Verifier {
    fn new() -> Self {
        Self {
            lines: Vec::new(),
            failures: Vec::new(),
        }
    }

    fn note(&mut self, msg: impl Into<String>) {
        self.lines.push(msg.into());
    }

    fn check(&mut self, cond: bool, msg: impl Into<String>) {
        let msg = msg.into();
        if cond {
            self.lines.push(format!("  ok   {msg}"));
        } else {
            self.lines.push(format!("  FAIL {msg}"));
            self.failures.push(msg);
        }
    }

    fn fail(&mut self, msg: impl Into<String>) {
        let msg = msg.into();
        self.lines.push(format!("  FAIL {msg}"));
        self.failures.push(msg);
    }

    fn into_report(mut self) -> AtlasVerifyReport {
        self.lines.push(String::new());
        if !self.failures.is_empty() {
            self.lines.push(format!(
                "VERIFY FAILED: {} check(s): {:?}",
                self.failures.len(),
                self.failures
            ));
        }
        AtlasVerifyReport {
            lines: self.lines,
            failures: self.failures,
        }
    }
}

fn check_header(
    words: &[u32],
    want_magic: u32,
    want_magic_str: &str,
    want_versions: &[u32],
    file: &str,
) -> Result<(u32, usize), String> {
    if words.len() < 3 {
        return Err(format!("{file}: shorter than 12-byte header"));
    }
    if words[0] != want_magic {
        let got_bytes = words[0].to_le_bytes();
        let got_str = String::from_utf8_lossy(&got_bytes);
        return Err(format!(
            "{file}: magic {got_str:?} ({:#x}) != {want_magic_str:?}",
            words[0]
        ));
    }
    let version = words[1];
    let header_bytes = words[2] as usize;
    if !want_versions.contains(&version) {
        return Err(format!(
            "{file}: version {version} not in {want_versions:?}"
        ));
    }
    if !header_bytes.is_multiple_of(4) || header_bytes / 4 > words.len() {
        return Err(format!(
            "{file}: invalid headerBytes {header_bytes} for {} words",
            words.len()
        ));
    }
    Ok((version, header_bytes))
}

struct FontRec {
    upem: u32,
    asc: i32,
    desc: i32,
    name: String,
}

struct SlotRec {
    font_idx: u32,
    flags: u32,
    emoji_cell: u32,
    curve_start: u32,
    curve_count: u32,
    bbox: [f32; 4],
}

/// Port of `tools/verify_atlas.py`: structural and semantic verification of all
/// six atlas binaries under `atlas_dir`. Never panics on corrupted inputs.
pub(crate) fn verify_atlas(atlas_dir: &Path) -> AtlasVerifyReport {
    let mut v = Verifier::new();

    // ── curves.bin ───────────────────────────────────────────────────────────
    v.note("curves.bin");
    let curves_w = match read_u32_words(&atlas_dir.join("curves.bin")) {
        Ok(w) => w,
        Err(e) => {
            v.fail(e);
            return v.into_report();
        }
    };
    let (_cv_ver, cv_hbytes) = match check_header(&curves_w, MAGIC_CV, "G3CV", &[1], "curves.bin") {
        Ok(h) => h,
        Err(e) => {
            v.fail(e);
            return v.into_report();
        }
    };
    if curves_w.len() < 7 {
        v.fail("curves.bin: truncated header fields");
        return v.into_report();
    }
    let (cw, ch, curve_count, texels_per_curve) =
        (curves_w[3], curves_w[4], curves_w[5], curves_w[6]);
    v.check(
        cv_hbytes == 32,
        format!("headerBytes == 32 (got {cv_hbytes})"),
    );
    v.check(cw == 1024, format!("width == 1024 (got {cw})"));
    let curve_payload = &curves_w[cv_hbytes / 4..];
    let expected_curve_payload = (cw as usize)
        .checked_mul(ch as usize)
        .and_then(|x| x.checked_mul(4));
    v.check(
        expected_curve_payload == Some(curve_payload.len()),
        format!(
            "payload texels == {cw}x{ch}x4 (got {})",
            curve_payload.len()
        ),
    );
    let expected_ch = if cw == 0 {
        None
    } else {
        (curve_count as u64)
            .checked_mul(texels_per_curve as u64)
            .map(|t| t.div_ceil(cw as u64).max(1))
    };
    v.check(
        expected_ch == Some(ch as u64),
        "height matches curveCount (row-aligned)",
    );
    v.check(texels_per_curve == 2, "2 texels per curve");
    let used = (curve_count as usize)
        .checked_mul(texels_per_curve as usize)
        .and_then(|x| x.checked_mul(4));
    match used {
        Some(u) if u <= curve_payload.len() => {
            v.check(
                curve_payload[..u].iter().all(|&val| val <= 65535),
                "all used curve coords fit uint16",
            );
            v.check(
                curve_payload[u..].iter().all(|&val| val == 0),
                "row padding is zero",
            );
        }
        _ => {
            v.fail("curves.bin: used curve texels exceed payload length");
        }
    }

    // ── glyphmap.bin ─────────────────────────────────────────────────────────
    v.note("glyphmap.bin");
    let map_w = match read_u32_words(&atlas_dir.join("glyphmap.bin")) {
        Ok(w) => w,
        Err(e) => {
            v.fail(e);
            return v.into_report();
        }
    };
    let (_gm_ver, gm_hbytes) = match check_header(&map_w, MAGIC_GM, "G3GM", &[1], "glyphmap.bin") {
        Ok(h) => h,
        Err(e) => {
            v.fail(e);
            return v.into_report();
        }
    };
    if map_w.len() < 6 {
        v.fail("glyphmap.bin: truncated header fields");
        return v.into_report();
    }
    let (mw, mh, entry_count) = (map_w[3], map_w[4], map_w[5]);
    let map_payload = &map_w[gm_hbytes / 4..];
    let expected_map_payload = (mw as usize)
        .checked_mul(mh as usize)
        .and_then(|x| x.checked_mul(4));
    v.check(
        expected_map_payload == Some(map_payload.len()),
        format!("payload texels == {mw}x{mh}x4"),
    );
    let expected_mh = if mw == 0 {
        None
    } else {
        Some((entry_count as u64).div_ceil(mw as u64).max(1))
    };
    v.check(expected_mh == Some(mh as u64), "height matches entryCount");

    let mut bitmap_slots = 0usize;
    let mut outline_slots = 0usize;
    let mut empty_slots = 0usize;
    let mut prev_start: Option<u32> = None;
    let mut monotonic = true;
    let mut in_range = true;
    let entry_count_usize = entry_count as usize;
    if entry_count_usize.saturating_mul(4) > map_payload.len() {
        v.fail("glyphmap.bin: entryCount exceeds map payload");
        return v.into_report();
    }
    for g in 1..entry_count_usize {
        let s = map_payload[g * 4];
        let c = map_payload[g * 4 + 1];
        let mode = map_payload[g * 4 + 2];
        if mode == 1 {
            bitmap_slots += 1;
            if s != 0 || c != 0 {
                in_range = false;
            }
        } else if c > 0 {
            outline_slots += 1;
            if prev_start.is_some_and(|p| s < p) {
                monotonic = false;
            }
            prev_start = Some(s);
            if s.checked_add(c).is_none_or(|end| end > curve_count) {
                in_range = false;
            }
        } else {
            empty_slots += 1;
        }
    }
    v.check(
        in_range,
        "all curve ranges within [0, curveCount); bitmap entries are [0,0,1,cell]",
    );
    v.check(
        monotonic,
        "curveStart is monotonically non-decreasing across outline glyphs",
    );
    v.note(format!(
        "       outline={outline_slots} empty={empty_slots} bitmap={bitmap_slots} entries={entry_count}"
    ));

    // ── glyphs.bin ───────────────────────────────────────────────────────────
    v.note("glyphs.bin");
    let gl_w = match read_u32_words(&atlas_dir.join("glyphs.bin")) {
        Ok(w) => w,
        Err(e) => {
            v.fail(e);
            return v.into_report();
        }
    };
    let (_gl_ver, gl_hbytes) = match check_header(&gl_w, MAGIC_GL, "G3GL", &[1], "glyphs.bin") {
        Ok(h) => h,
        Err(e) => {
            v.fail(e);
            return v.into_report();
        }
    };
    if gl_w.len() < 10 {
        v.fail("glyphs.bin: truncated header fields");
        return v.into_report();
    }
    let font_count = gl_w[3] as usize;
    let slot_count = gl_w[4] as usize;
    let primary_upem = gl_w[5];
    let primary_adv = gl_w[6];
    let primary_emh = gl_w[7];
    let font_rec_b = gl_w[8];
    let slot_rec_b = gl_w[9];
    v.check(
        font_rec_b == 64 && slot_rec_b == 56,
        format!("record sizes 64/56 (got {font_rec_b}/{slot_rec_b})"),
    );
    v.check(
        slot_count == entry_count_usize,
        "slotCount == glyphmap entryCount",
    );

    let mut o = gl_hbytes / 4;
    let font_words = match font_count.checked_mul(16) {
        Some(n) => n,
        None => {
            v.fail("glyphs.bin: font_count overflow");
            return v.into_report();
        }
    };
    let fonts_slice = match slice_range(&gl_w, o, font_words, "glyphs.bin fonts") {
        Ok(s) => s,
        Err(e) => {
            v.fail(e);
            return v.into_report();
        }
    };
    let mut fonts: Vec<FontRec> = Vec::with_capacity(font_count);
    for (i, r) in fonts_slice.as_chunks::<16>().0.iter().enumerate() {
        let mut raw_name = Vec::with_capacity(48);
        for &word in &r[4..16] {
            raw_name.extend_from_slice(&word.to_le_bytes());
        }
        let nul = raw_name
            .iter()
            .position(|&b| b == 0)
            .unwrap_or(raw_name.len());
        let name = match std::str::from_utf8(&raw_name[..nul]) {
            Ok(s) => s.to_string(),
            Err(e) => {
                v.fail(format!(
                    "glyphs.bin: font[{i}] name is not valid UTF-8: {e}"
                ));
                return v.into_report();
            }
        };
        let rec = FontRec {
            upem: r[0],
            asc: r[1] as i32,
            desc: r[2] as i32,
            name,
        };
        v.note(format!(
            "       font[{i}] {}: upem={} asc={} desc={}",
            rec.name, rec.upem, rec.asc, rec.desc
        ));
        fonts.push(rec);
    }
    o += font_words;

    let slot_words = match slot_count.checked_mul(14) {
        Some(n) => n,
        None => {
            v.fail("glyphs.bin: slot_count overflow");
            return v.into_report();
        }
    };
    let slots_slice = match slice_range(&gl_w, o, slot_words, "glyphs.bin slots") {
        Ok(s) => s,
        Err(e) => {
            v.fail(e);
            return v.into_report();
        }
    };
    let mut slots: Vec<SlotRec> = Vec::with_capacity(slot_count);
    for r in slots_slice.as_chunks::<14>().0 {
        slots.push(SlotRec {
            font_idx: r[0],
            flags: r[2],
            emoji_cell: r[3],
            curve_start: r[7],
            curve_count: r[8],
            bbox: [
                f32::from_bits(r[9]),
                f32::from_bits(r[10]),
                f32::from_bits(r[11]),
                f32::from_bits(r[12]),
            ],
        });
    }
    o += slot_words;

    let name_offsets = match slice_range(&gl_w, o, slot_count, "glyphs.bin name_offsets") {
        Ok(s) => s,
        Err(e) => {
            v.fail(e);
            return v.into_report();
        }
    };
    o += slot_count;
    let Some(&blob_len_u32) = gl_w.get(o) else {
        v.fail("glyphs.bin: missing names blob length");
        return v.into_report();
    };
    let blob_len = blob_len_u32 as usize;
    let mut names_blob = Vec::with_capacity(gl_w[o + 1..].len() * 4);
    for &word in &gl_w[o + 1..] {
        names_blob.extend_from_slice(&word.to_le_bytes());
    }
    if names_blob.len() < blob_len {
        v.fail(format!(
            "glyphs.bin: names blob truncated ({} < {blob_len})",
            names_blob.len()
        ));
        return v.into_report();
    }
    names_blob.truncate(blob_len);

    let slot_name = |i: usize| -> String {
        let start = name_offsets[i] as usize;
        let end = if i + 1 < slot_count {
            name_offsets[i + 1] as usize
        } else {
            blob_len
        };
        if start <= end && end <= names_blob.len() {
            String::from_utf8_lossy(&names_blob[start..end]).into_owned()
        } else {
            String::new()
        }
    };

    // Cross-check slots vs glyphmap texels.
    let mut mismatch = 0usize;
    let shared_slots = slot_count.min(entry_count_usize);
    for g in 0..shared_slots {
        let s = map_payload[g * 4];
        let c = map_payload[g * 4 + 1];
        let mode = map_payload[g * 4 + 2];
        let cell = map_payload[g * 4 + 3];
        let sm = &slots[g];
        if sm.curve_start != s || sm.curve_count != c {
            mismatch += 1;
        }
        if (mode == 1) != ((sm.flags & SLOT_FLAG_BITMAP) != 0) {
            mismatch += 1;
        }
        if mode == 1 && sm.emoji_cell != cell {
            mismatch += 1;
        }
        if sm.curve_count > 0 {
            let [x0, y0, x1, y1] = sm.bbox;
            let bbox_ok =
                -0.02 <= x0 && x0 <= x1 && x1 <= 1.02 && -0.02 <= y0 && y0 <= y1 && y1 <= 1.02;
            if !bbox_ok {
                mismatch += 1;
            }
        }
    }
    v.check(
        mismatch == 0,
        format!("glyphs.bin records agree with glyphmap texels ({mismatch} mismatches)"),
    );
    v.check(
        slots.first().is_some_and(|s| s.font_idx == FONTIDX_BLANK),
        "slot 0 is the blank slot",
    );
    v.check(
        fonts.first().is_some_and(|f| primary_upem == f.upem),
        "primaryUpem == font[0].upem",
    );

    // ── codepoints.bin ───────────────────────────────────────────────────────
    v.note("codepoints.bin");
    let cp_w = match read_u32_words(&atlas_dir.join("codepoints.bin")) {
        Ok(w) => w,
        Err(e) => {
            v.fail(e);
            return v.into_report();
        }
    };
    let (_cp_ver, cp_hbytes) = match check_header(&cp_w, MAGIC_CP, "G3CP", &[2], "codepoints.bin") {
        Ok(h) => h,
        Err(e) => {
            v.fail(e);
            return v.into_report();
        }
    };
    if cp_w.len() < CP_HEADER_WORDS {
        v.fail("codepoints.bin: truncated header fields");
        return v.into_report();
    }
    let block_shift = cp_w[3];
    let bi_len = cp_w[4] as usize;
    let block_count = cp_w[5];
    let stride = cp_w[6] as usize;
    let mapped = cp_w[7];
    let miss_adv = cp_w[8];
    let miss_h = cp_w[9];
    let trie_upem = cp_w[10];
    v.check(
        block_shift == BLOCK_SHIFT && bi_len == (0x110000 >> BLOCK_SHIFT) && stride == ENTRY_STRIDE,
        "trie constants (shift=8, index=4352, stride=4)",
    );
    v.check(
        miss_adv == primary_adv && miss_h == primary_emh && trie_upem == primary_upem,
        "trie missing-advance/height/upem match glyphs.bin header",
    );
    let bitmap_adv = cp_w[11];
    let seq_count = cp_w[12] as usize;
    let seq_max = cp_w[13] as usize;
    let seq_off = cp_w[14] as usize;
    let class_off = cp_w[15] as usize;
    let class_words = cp_w[16] as usize;

    let cp_o = cp_hbytes / 4;
    let block_index = match slice_range(&cp_w, cp_o, bi_len, "codepoints.bin blockIndex") {
        Ok(s) => s,
        Err(e) => {
            v.fail(e);
            return v.into_report();
        }
    };
    let expected_blocks_words = (block_count as usize)
        .checked_mul(256)
        .and_then(|x| x.checked_mul(ENTRY_STRIDE));
    let expected_seq_off =
        expected_blocks_words.and_then(|bw| cp_o.checked_add(bi_len)?.checked_add(bw));
    v.check(
        expected_seq_off == Some(seq_off),
        "sequence section appended right after the blocks",
    );
    let blocks_start = cp_o + bi_len;
    let blocks = match cp_w.get(blocks_start..seq_off) {
        Some(s) => s,
        None => {
            v.fail("codepoints.bin: blocks slice out of bounds");
            return v.into_report();
        }
    };
    v.check(
        expected_blocks_words == Some(blocks.len()),
        "blocks length == blockCount*256*4",
    );
    let bi_in_range = block_index.iter().all(|&b| b < block_count);
    v.check(bi_in_range, "blockIndex entries < blockCount");
    v.check(
        block_index.first().copied().unwrap_or(0) != 0,
        "ASCII block 0 is mapped (not the missing block)",
    );

    // v2 sections: sequences + G3CC classes.
    v.check(
        Some(bitmap_adv) == primary_adv.checked_mul(2),
        "bitmapAdvanceFu == 2 x primary advance",
    );
    let seq_stride = match 2usize.checked_add(seq_max) {
        Some(s) => s,
        None => {
            v.fail("codepoints.bin: seq_stride overflow");
            return v.into_report();
        }
    };
    let seq_total_words = seq_count.checked_mul(seq_stride);
    v.check(
        seq_total_words.and_then(|n| seq_off.checked_add(n)) == Some(class_off),
        "sequence section spans exactly to the class section",
    );

    let mut seq_rows: Vec<(u32, usize, Vec<u32>)> = Vec::new();
    let mut bad_seq_lens = 0usize;
    if let Some(total) = seq_total_words {
        if let Ok(seq_slice) = slice_range(&cp_w, seq_off, total, "codepoints.bin sequences") {
            seq_rows.reserve(seq_count);
            for i in 0..seq_count {
                let ro = i * seq_stride;
                let slot = seq_slice[ro];
                let ln = seq_slice[ro + 1] as usize;
                if !(2..=seq_max).contains(&ln) {
                    bad_seq_lens += 1;
                    v.fail(format!("sequence {i}: len {ln} not in [2, {seq_max}]"));
                    seq_rows.push((slot, ln, Vec::new()));
                } else {
                    seq_rows.push((slot, ln, seq_slice[ro + 2..ro + 2 + ln].to_vec()));
                }
            }
            if bad_seq_lens == 0 {
                v.check(
                    true,
                    format!("all {seq_count} sequences have len in [2, {seq_max}]"),
                );
            }
        } else {
            v.fail("codepoints.bin: sequence section truncated");
        }
    } else {
        v.fail("codepoints.bin: sequence section size overflow");
    }

    v.check(
        seq_rows.windows(2).all(|pair| pair[0].2 < pair[1].2),
        "sequence section sorted by codepoint sequence",
    );
    v.check(
        !seq_rows.is_empty()
            && seq_rows
                .iter()
                .enumerate()
                .all(|(i, row)| Some(row.0) == seq_rows[0].0.checked_add(i as u32)),
        "sequence slots are base + index (the check_atlas.py rule)",
    );
    let fam_rows: Vec<&(u32, usize, Vec<u32>)> = seq_rows
        .iter()
        .filter(|r| r.2.as_slice() == FAMILY_SEQ)
        .collect();
    v.check(
        fam_rows.len() == 1 && fam_rows[0].0 == FAMILY_SLOT_PIN,
        format!(
            "the family ZWJ sequence resolves to slot {FAMILY_SLOT_PIN} (got {fam_rows:?}) — the pin from check_atlas.py"
        ),
    );

    match slice_range(
        &cp_w,
        class_off,
        class_words,
        "codepoints.bin class section",
    ) {
        Ok(class_sec) => {
            v.check(
                class_sec.first().copied() == Some(MAGIC_CC),
                "class section is a G3CC table",
            );
            let mut class_bytes = Vec::with_capacity(class_sec.len() * 4);
            for &word in class_sec {
                class_bytes.extend_from_slice(&word.to_le_bytes());
            }
            match fs::read(atlas_dir.join("cluster-classes.bin")) {
                Ok(g3cc) => {
                    v.check(
                        class_bytes == g3cc,
                        "class section is byte-identical to cluster-classes.bin",
                    );
                }
                Err(e) => v.fail(format!("cluster-classes.bin: {e}")),
            }
        }
        Err(e) => v.fail(e),
    }

    // Semantic spot checks via trie_lookup.
    let trie_lookup = |cp: u32| -> Option<(u32, u32, u32, u32)> {
        let b = *block_index.get((cp >> BLOCK_SHIFT) as usize)? as usize;
        let e = ((b << BLOCK_SHIFT) | ((cp as usize) & BLOCK_MASK)) * ENTRY_STRIDE;
        let s = blocks.get(e..e + 4)?;
        Some((s[0], s[1], s[2], s[3]))
    };

    if let Some((gid, ax, _ht, fl)) = trie_lookup(u32::from(b'A')) {
        v.check(
            gid > 0 && ax == primary_adv && fl == 0,
            format!("'A' → slot {gid}, advance {ax} fu (>0), flags {fl}"),
        );
        if let Some(s) = slots.get(gid as usize) {
            v.check(
                s.curve_count > 0 && slot_name(gid as usize) == "A",
                format!(
                    "slot {gid} is outline glyph 'A' with {} curves",
                    s.curve_count
                ),
            );
        } else {
            v.fail(format!("'A' resolved to out-of-range slot {gid}"));
        }
    } else {
        v.fail("'A' trie lookup out of bounds");
    }

    if let Some((gid, ax, _ht, fl)) = trie_lookup(u32::from(b' ')) {
        if let Some(s) = slots.get(gid as usize) {
            v.check(
                ax == primary_adv && s.curve_count == 0 && (fl & FLAG_MISSING) == 0,
                format!("space → slot {gid}: zero curves, positive advance, not missing"),
            );
        } else {
            v.fail(format!("space resolved to out-of-range slot {gid}"));
        }
    } else {
        v.fail("space trie lookup out of bounds");
    }

    if let Some((gid, ax, _ht, fl)) = trie_lookup(0x1F680) {
        v.check(
            (fl & FLAG_BITMAP) != 0 && gid >= 4431 && Some(ax) == primary_adv.checked_mul(2),
            format!(
                "U+1F680 (🚀, outside the web's core ranges) → appended bitmap slot {gid}, double advance"
            ),
        );
    } else {
        v.fail("U+1F680 trie lookup out of bounds");
    }

    if let Some((gid, _ax, _ht, fl)) = trie_lookup(0xE0020) {
        v.check(
            (fl & FLAG_MISSING) != 0 && gid == 0,
            "U+E0020 (tag space) → missing block, slot 0",
        );
    } else {
        v.fail("U+E0020 trie lookup out of bounds");
    }

    let mut found_emoji: Option<(u32, u32, u32)> = None;
    for cp in 0x1F400u32..=0x1F64F {
        if let Some((g2, ax2, _ht2, fl2)) = trie_lookup(cp) {
            if (fl2 & FLAG_BITMAP) != 0 {
                found_emoji = Some((g2, ax2, cp));
                break;
            }
        }
    }
    match found_emoji {
        Some((emoji_gid, emoji_ax, emoji_cp)) => {
            v.check(
                Some(emoji_ax) == primary_adv.checked_mul(2),
                format!(
                    "emoji U+{emoji_cp:04X} → bitmap slot {emoji_gid} with double-width advance {emoji_ax}"
                ),
            );
            if let Some(s) = slots.get(emoji_gid as usize) {
                v.check(
                    (s.flags & SLOT_FLAG_BITMAP) != 0 && s.emoji_cell != NO_CELL,
                    format!(
                        "bitmap slot {emoji_gid} carries emoji cell {}",
                        s.emoji_cell
                    ),
                );
            } else {
                v.fail(format!("emoji slot {emoji_gid} out of range"));
            }
        }
        None => v.fail("no bitmap emoji found in U+1F400..=U+1F64F"),
    }

    // ── emoji-sheet.bin ──────────────────────────────────────────────────────
    match read_u32_words(&atlas_dir.join("emoji-sheet.bin")) {
        Ok(sheet_words) if sheet_words.len() >= 6 => {
            v.check(sheet_words[0] == MAGIC_ES, "emoji-sheet.bin magic");
            let sheet_cells = sheet_words[5];
            let with_cell: Vec<&SlotRec> = slots
                .iter()
                .filter(|s| (s.flags & SLOT_FLAG_BITMAP) != 0 && s.emoji_cell != NO_CELL)
                .collect();
            let without = slots
                .iter()
                .filter(|s| (s.flags & SLOT_FLAG_BITMAP) != 0 && s.emoji_cell == NO_CELL)
                .count();
            v.check(
                with_cell.iter().all(|s| s.emoji_cell < sheet_cells),
                format!("every bitmap slot's emojiCell indexes the sheet ({sheet_cells} cells)"),
            );
            v.check(
                !with_cell.is_empty(),
                format!(
                    "{} bitmap slots have a sheet cell, {without} have none",
                    with_cell.len()
                ),
            );
        }
        Ok(_) => v.fail("emoji-sheet.bin: shorter than header"),
        Err(e) => v.fail(e),
    }

    for cp in [0xFE0Fu32, 0x200D] {
        if let Some((g2, _, _, fl2)) = trie_lookup(cp) {
            v.note(format!("       U+{cp:04X}: slot {g2} flags {fl2}"));
        }
    }
    if let Some((g2, _, _, fl2)) = trie_lookup(0x0378) {
        v.note(format!(
            "       U+0378 (unassigned, mapped block): slot {g2} flags {fl2}"
        ));
    }

    if v.failures.is_empty() {
        v.note(String::new());
        v.note("VERIFY OK — all checks passed.");
        v.note(format!(
            "glyphs: {slot_count} slots ({outline_slots} outline, {empty_slots} empty, {bitmap_slots} bitmap) · \
             curves: {curve_count} · curve tex {cw}x{ch} · map tex {mw}x{mh} · \
             trie: {mapped} codepoints in {block_count} blocks"
        ));
        return AtlasVerifyReport {
            lines: v.lines,
            failures: v.failures,
        };
    }

    v.into_report()
}

/// CLI entrypoint for `atlas-verify` (`tools/verify_atlas.py`).
pub(crate) fn run_atlas_verify(args: &AtlasVerifyArgs) -> ExitCode {
    let dir = args
        .atlas_dir
        .clone()
        .unwrap_or_else(|| workspace_root().join("assets/atlas"));
    let report = verify_atlas(&dir);
    for line in &report.lines {
        println!("{line}");
    }
    if report.failures.is_empty() {
        ExitCode::SUCCESS
    } else {
        ExitCode::from(1)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    struct TempDir(PathBuf);
    impl TempDir {
        fn new(tag: &str) -> Self {
            static COUNTER: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
            let n = COUNTER.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            let dir = std::env::temp_dir().join(format!(
                "glyph-atlas-verify-{tag}-{}-{n}",
                std::process::id()
            ));
            let _ = fs::remove_dir_all(&dir);
            fs::create_dir_all(&dir).expect("create temp dir");
            Self(dir)
        }
    }
    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    fn copy_real_atlas(dst: &Path) {
        let src = workspace_root().join("assets/atlas");
        for name in [
            "curves.bin",
            "glyphmap.bin",
            "glyphs.bin",
            "codepoints.bin",
            "cluster-classes.bin",
            "emoji-sheet.bin",
        ] {
            fs::copy(src.join(name), dst.join(name)).expect("copy atlas bin");
        }
    }

    fn patch_le_u32(path: &Path, word_idx: usize, val: u32) {
        let mut bytes = fs::read(path).unwrap();
        let off = word_idx * 4;
        bytes[off..off + 4].copy_from_slice(&val.to_le_bytes());
        fs::write(path, bytes).unwrap();
    }

    #[test]
    fn real_atlas_passes_both_tables_and_full_verify() {
        let atlas = workspace_root().join("assets/atlas");

        let tables = check_atlas_tables(&atlas).expect("atlas-tables passes on real repo");
        assert!(
            tables
                .lines
                .last()
                .is_some_and(|l| l.starts_with("ATLAS TABLES OK:")),
            "must emit pass_line ATLAS TABLES OK"
        );
        assert_eq!(tables.block_count, 39);
        assert_eq!(tables.seq_count, 4166);
        assert_eq!(tables.slot_count, 9427);

        let report = verify_atlas(&atlas);
        assert!(
            report.failures.is_empty(),
            "atlas-verify failed on real repo: {:?}",
            report.failures
        );
        assert!(
            report.lines.iter().any(|l| l.starts_with("VERIFY OK")),
            "must emit pass_line VERIFY OK"
        );
    }

    #[test]
    fn counterfactual_atlas_tables_rejects_bad_magic_counts_and_pins() {
        // 1. Bad codepoints.bin magic.
        let tmp = TempDir::new("tables-magic");
        copy_real_atlas(&tmp.0);
        patch_le_u32(&tmp.0.join("codepoints.bin"), 0, 0x1234_5678);
        assert!(check_atlas_tables(&tmp.0)
            .unwrap_err()
            .contains("bad magic"));

        // 2. upem mismatch with glyphs.bin.
        let tmp = TempDir::new("tables-upem");
        copy_real_atlas(&tmp.0);
        patch_le_u32(&tmp.0.join("glyphs.bin"), 5, 1000);
        assert!(check_atlas_tables(&tmp.0)
            .unwrap_err()
            .contains("upem mismatch"));

        // 3. Mutated pinned lookup for 'A' (0x0041).
        let tmp = TempDir::new("tables-pin-a");
        copy_real_atlas(&tmp.0);
        let cp = read_u32_words(&tmp.0.join("codepoints.bin")).unwrap();
        let bi_len = cp[4] as usize;
        let blocks_start = CP_HEADER_WORDS + bi_len;
        let blk = cp[CP_HEADER_WORDS] as usize; // block for 0x0041 >> 8 == 0
        let entry_word = blocks_start + (((blk << 8) | 0x41) * 4);
        patch_le_u32(&tmp.0.join("codepoints.bin"), entry_word, 999);
        assert!(check_atlas_tables(&tmp.0).unwrap_err().contains("'A'"));

        // 4. Mutated pinned ZWJ family sequence slot.
        let tmp = TempDir::new("tables-pin-fam");
        copy_real_atlas(&tmp.0);
        let seq_count = cp[12] as usize;
        let seq_max = cp[13] as usize;
        let seq_off = cp[14] as usize;
        let seq_stride = 2 + seq_max;
        let mut fam_word = None;
        for i in 0..seq_count {
            let o = seq_off + i * seq_stride;
            let ln = cp[o + 1] as usize;
            if ln == FAMILY_SEQ.len() && cp[o + 2..o + 2 + ln] == FAMILY_SEQ {
                fam_word = Some(o);
                break;
            }
        }
        patch_le_u32(&tmp.0.join("codepoints.bin"), fam_word.unwrap(), 6820);
        assert!(check_atlas_tables(&tmp.0)
            .unwrap_err()
            .contains("sequence pin"));

        // 5. Corrupted embedded G3CC magic.
        let tmp = TempDir::new("tables-g3cc");
        copy_real_atlas(&tmp.0);
        let class_off = cp[15] as usize;
        patch_le_u32(&tmp.0.join("codepoints.bin"), class_off, 0xDEAD_BEEF);
        assert!(check_atlas_tables(&tmp.0)
            .unwrap_err()
            .contains("not a G3CC table"));

        // 6. Non-em height in a block entry.
        let tmp = TempDir::new("tables-em-height");
        copy_real_atlas(&tmp.0);
        patch_le_u32(&tmp.0.join("codepoints.bin"), blocks_start + 2, 123);
        assert!(check_atlas_tables(&tmp.0)
            .unwrap_err()
            .contains("want the em height"));
    }

    #[test]
    fn counterfactual_atlas_verify_rejects_bad_magic_padding_mismatch_and_sheet_bounds() {
        // 1. Bad curves.bin magic.
        let tmp = TempDir::new("verify-curves-magic");
        copy_real_atlas(&tmp.0);
        patch_le_u32(&tmp.0.join("curves.bin"), 0, 0);
        let r = verify_atlas(&tmp.0);
        assert!(!r.failures.is_empty());
        assert!(r.failures[0].contains("curves.bin: magic"));

        // 2. Non-zero row padding in curves.bin.
        let tmp = TempDir::new("verify-curves-pad");
        copy_real_atlas(&tmp.0);
        let curves_words = read_u32_words(&tmp.0.join("curves.bin")).unwrap().len();
        patch_le_u32(&tmp.0.join("curves.bin"), curves_words - 1, 1);
        let r = verify_atlas(&tmp.0);
        assert!(
            r.failures.iter().any(|f| f.contains("row padding is zero")),
            "{:?}",
            r.failures
        );

        // 3. glyphmap.bin vs glyphs.bin mismatch.
        let tmp = TempDir::new("verify-map-mismatch");
        copy_real_atlas(&tmp.0);
        // Header is 8 words; entry 34 is 'A' at word 8 + 34*4.
        patch_le_u32(&tmp.0.join("glyphmap.bin"), 8 + 34 * 4 + 1, 1);
        let r = verify_atlas(&tmp.0);
        assert!(
            r.failures
                .iter()
                .any(|f| f.contains("glyphs.bin records agree with glyphmap texels")),
            "{:?}",
            r.failures
        );

        // 4. cluster-classes.bin drift vs codepoints.bin class section.
        let tmp = TempDir::new("verify-g3cc-drift");
        copy_real_atlas(&tmp.0);
        let cc_path = tmp.0.join("cluster-classes.bin");
        let mut cc = fs::read(&cc_path).unwrap();
        let last = cc.len() - 1;
        cc[last] ^= 0xFF;
        fs::write(&cc_path, cc).unwrap();
        let r = verify_atlas(&tmp.0);
        assert!(
            r.failures
                .iter()
                .any(|f| f.contains("byte-identical to cluster-classes.bin")),
            "{:?}",
            r.failures
        );

        // 5. emoji-sheet.bin bad magic and cell count too small.
        let tmp = TempDir::new("verify-sheet");
        copy_real_atlas(&tmp.0);
        patch_le_u32(&tmp.0.join("emoji-sheet.bin"), 0, 0xBAD0_0000);
        patch_le_u32(&tmp.0.join("emoji-sheet.bin"), 5, 1);
        let r = verify_atlas(&tmp.0);
        assert!(
            r.failures
                .iter()
                .any(|f| f.contains("emoji-sheet.bin magic")),
            "{:?}",
            r.failures
        );
        assert!(
            r.failures.iter().any(|f| f.contains("indexes the sheet")),
            "{:?}",
            r.failures
        );

        // 6. Unsorted sequence section in codepoints.bin.
        let tmp = TempDir::new("verify-seq-order");
        copy_real_atlas(&tmp.0);
        let cp = read_u32_words(&tmp.0.join("codepoints.bin")).unwrap();
        let seq_off = cp[14] as usize;
        patch_le_u32(&tmp.0.join("codepoints.bin"), seq_off + 2, 0x0010_FFFF);
        let r = verify_atlas(&tmp.0);
        assert!(
            r.failures
                .iter()
                .any(|f| f.contains("sequence section sorted")),
            "{:?}",
            r.failures
        );
    }
}
