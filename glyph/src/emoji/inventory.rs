//! Diagnostic inventory and structural invariant checks for the vendored colour-emoji font.
//!
//! Port of `tools/emoji_inventory.py`. Walks the font via [`crate::emoji::font`], prints
//! the sheet-geometry and texture-budget numbers, and asserts uniform cell dimensions,
//! PNG/metrics agreement, and full reachability of every bitmap via `cmap` or `GSUB`.

use clap::Args;
use std::collections::{BTreeMap, BTreeSet};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::ExitCode;

use crate::emoji::font::{self, EmojiFont};
use crate::emoji::sheet::fmt_commas;

/// Arguments for the `emoji-inventory` diagnostic command.
#[derive(Args, Debug, Default, Clone)]
pub(crate) struct EmojiInventoryArgs {
    /// Override source colour-emoji font path (defaults to vendored NotoColorEmoji.ttf).
    #[arg(long)]
    pub(crate) font: Option<PathBuf>,
}

/// Render the full inventory report to `out` and assert every font invariant.
pub(crate) fn run_inventory_to(
    ef: &EmojiFont,
    repo_root: &Path,
    out: &mut dyn Write,
) -> Result<(), String> {
    let rel_path = ef.path.strip_prefix(repo_root).unwrap_or(&ef.path);
    writeln!(out, "font      {}", rel_path.display()).map_err(|e| e.to_string())?;
    writeln!(out, "sha256    {}", ef.sha256).map_err(|e| e.to_string())?;
    writeln!(out, "version   {}", ef.version).map_err(|e| e.to_string())?;
    writeln!(
        out,
        "upem {}  hhea asc/desc {}/{}  glyphs {}",
        ef.upem, ef.ascender, ef.descender, ef.num_glyphs
    )
    .map_err(|e| e.to_string())?;
    writeln!(
        out,
        "strike    {} ppem, asc/desc {}/{} px",
        ef.ppem, ef.strike_ascender, ef.strike_descender
    )
    .map_err(|e| e.to_string())?;

    let cells = &ef.cells;
    if ef.glyph_order.len() != ef.num_glyphs as usize {
        return Err(format!(
            "FAIL  glyph_order length {} != num_glyphs {}",
            ef.glyph_order.len(),
            ef.num_glyphs
        ));
    }
    if cells.is_empty() {
        return Err("FAIL  font contains zero bitmap glyphs".to_string());
    }

    let mut sizes: BTreeMap<(u32, u32), usize> = BTreeMap::new();
    let mut metrics: BTreeMap<(u32, u32), usize> = BTreeMap::new();
    let mut total_png: u64 = 0;
    let mut max_png: u64 = 0;
    for c in cells.values() {
        let psz = c.png_size()?;
        *sizes.entry(psz).or_insert(0) += 1;
        *metrics.entry((c.width, c.height)).or_insert(0) += 1;
        let len = c.png.len() as u64;
        total_png += len;
        max_png = max_png.max(len);
    }
    let mean_png = total_png / (cells.len() as u64);
    writeln!(
        out,
        "\nbitmaps   {} glyphs, CBDT format 17, PNG bytes {} (mean {}, max {})",
        cells.len(),
        fmt_commas(total_png),
        fmt_commas(mean_png),
        fmt_commas(max_png),
    )
    .map_err(|e| e.to_string())?;
    writeln!(
        out,
        "png sizes {}   metric sizes {}",
        fmt_pair_counts(&sizes),
        fmt_pair_counts(&metrics),
    )
    .map_err(|e| e.to_string())?;

    for c in cells.values() {
        let psz = c.png_size()?;
        if psz != (c.width, c.height) {
            let msg = format!(
                "FAIL  glyph {} ({}): PNG {:?} != metrics {:?}",
                c.glyph_id,
                c.name,
                psz,
                (c.width, c.height)
            );
            let _ = writeln!(out, "{msg}");
            return Err(msg);
        }
    }
    if sizes.len() != 1 {
        let msg =
            "FAIL  more than one bitmap size; the sheet format assumes a uniform cell".to_string();
        let _ = writeln!(out, "{msg}");
        return Err(msg);
    }
    let (&(w, h), _) = sizes.iter().next().expect("checked len == 1");

    let mut bearings: BTreeMap<(i32, i32, u32), usize> = BTreeMap::new();
    for c in cells.values() {
        *bearings
            .entry((c.bearing_x, c.bearing_y, c.advance))
            .or_insert(0) += 1;
    }
    writeln!(
        out,
        "bearings  (x, y, advance) over all cells: {}",
        fmt_triple_counts(&bearings)
    )
    .map_err(|e| e.to_string())?;

    let single = ef.single_codepoint_cells();
    let seq_only = ef.sequence_only_cells();
    let no_bitmap: Vec<u32> = ef
        .cmap
        .iter()
        .filter(|(_, g)| !cells.contains_key(g))
        .map(|(&cp, _)| cp)
        .collect();
    writeln!(
        out,
        "\ncmap      {} codepoints; {} reach a bitmap, {} do not (structural: NUL, CR, space, ZWJ, the tag characters)",
        ef.cmap.len(),
        single.len(),
        no_bitmap.len(),
    )
    .map_err(|e| e.to_string())?;
    let head_cps = no_bitmap
        .iter()
        .take(6)
        .map(|cp| format!("U+{cp:04X}"))
        .collect::<Vec<_>>()
        .join(" ");
    let tail_start = no_bitmap.len().saturating_sub(2);
    let tail_cps = no_bitmap[tail_start..]
        .iter()
        .map(|cp| format!("U+{cp:04X}"))
        .collect::<Vec<_>>()
        .join(" ");
    writeln!(out, "          without bitmap: {head_cps} … {tail_cps}")
        .map_err(|e| e.to_string())?;
    let above = single.keys().filter(|&&cp| cp >= 0x1F000).count();
    let below = single.len() - above;
    writeln!(
        out,
        "          single-codepoint bitmaps >= U+1F000: {above}, below: {below}"
    )
    .map_err(|e| e.to_string())?;

    let mut lens: BTreeMap<usize, usize> = BTreeMap::new();
    let mut targets: BTreeSet<u32> = BTreeSet::new();
    for l in &ef.ligatures {
        *lens.entry(l.codepoints.len()).or_insert(0) += 1;
        targets.insert(l.glyph_id);
    }
    writeln!(
        out,
        "\nsequences {} GSUB ligature rules -> {} glyphs; lengths {}",
        ef.ligatures.len(),
        targets.len(),
        fmt_usize_counts(&lens),
    )
    .map_err(|e| e.to_string())?;
    let single_gids: BTreeSet<u32> = single.values().copied().collect();
    let by_either = if cells.len() == single.len() + seq_only.len() {
        "all"
    } else {
        "NOT ALL"
    };
    writeln!(
        out,
        "          bitmaps reachable only by a sequence: {}; by either: {by_either} ({} = {} single + {} sequence-only)",
        seq_only.len(),
        cells.len(),
        single.len(),
        seq_only.len(),
    )
    .map_err(|e| e.to_string())?;

    let unreachable: Vec<u32> = cells
        .keys()
        .copied()
        .filter(|g| !single_gids.contains(g) && !targets.contains(g))
        .collect();
    if !unreachable.is_empty() {
        let msg = format!(
            "FAIL  {} bitmaps reachable by neither cmap nor ligature",
            unreachable.len()
        );
        let _ = writeln!(out, "{msg}");
        return Err(msg);
    }

    let (web_lo, web_hi) = (0x1F400u32, 0x1F64Fu32);
    let covered = single
        .keys()
        .filter(|&&cp| (web_lo..=web_hi).contains(&cp))
        .count();
    writeln!(
        out,
        "\nweb range U+{web_lo:04X}..U+{web_hi:04X}: {covered} of {} codepoints have a bitmap here",
        web_hi - web_lo + 1
    )
    .map_err(|e| e.to_string())?;

    let px = (cells.len() as u64) * u64::from(w) * u64::from(h);
    let mib_base = (px as f64 * 4.0 / (1u64 << 20) as f64).round() as u64;
    let mib_mips = (px as f64 * 4.0 * 4.0 / 3.0 / (1u64 << 20) as f64).round() as u64;
    let cols = 8192 / w;
    let rows = (cells.len() as u32).div_ceil(cols);
    writeln!(
        out,
        "\ntexture   every cell as RGBA8: {} x {w}x{h} = {} MiB base level, ~{} MiB with mipmaps; \
         {} cells of {w}x{h} tile an 8192-wide sheet in {rows} rows = {} px tall",
        cells.len(),
        fmt_commas(mib_base),
        fmt_commas(mib_mips),
        cells.len(),
        fmt_commas(u64::from(rows) * u64::from(h)),
    )
    .map_err(|e| e.to_string())?;
    writeln!(out, "\nemoji-inventory: ok").map_err(|e| e.to_string())?;
    Ok(())
}

fn fmt_pair_counts(map: &BTreeMap<(u32, u32), usize>) -> String {
    let inner = map
        .iter()
        .map(|((a, b), n)| format!("({a}, {b}): {n}"))
        .collect::<Vec<_>>()
        .join(", ");
    format!("{{{inner}}}")
}

fn fmt_triple_counts(map: &BTreeMap<(i32, i32, u32), usize>) -> String {
    let inner = map
        .iter()
        .map(|((a, b, c), n)| format!("({a}, {b}, {c}): {n}"))
        .collect::<Vec<_>>()
        .join(", ");
    format!("{{{inner}}}")
}

fn fmt_usize_counts(map: &BTreeMap<usize, usize>) -> String {
    let inner = map
        .iter()
        .map(|(k, v)| format!("{k}: {v}"))
        .collect::<Vec<_>>()
        .join(", ");
    format!("{{{inner}}}")
}

/// CLI entrypoint for `emoji-inventory`.
pub(crate) fn run_emoji_inventory(args: &EmojiInventoryArgs) -> ExitCode {
    let font_path = args.font.clone().unwrap_or_else(font::default_font_path);
    let ef = match font::load(&font_path) {
        Ok(ef) => ef,
        Err(e) => {
            eprintln!("FAIL  {e}");
            return ExitCode::from(1);
        }
    };
    let mut buf = Vec::new();
    match run_inventory_to(&ef, &crate::paths::root(), &mut buf) {
        Ok(()) => {
            print!("{}", String::from_utf8_lossy(&buf));
            ExitCode::SUCCESS
        }
        Err(e) => {
            if !buf.is_empty() {
                print!("{}", String::from_utf8_lossy(&buf));
            }
            if e.starts_with("FAIL  ") {
                eprintln!("{e}");
            } else {
                eprintln!("FAIL  {e}");
            }
            ExitCode::from(1)
        }
    }
}
