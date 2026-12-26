//! Pure-Rust port of `tools/gen_cluster_table.py`: bake the grapheme-cluster
//! class table (`assets/atlas/cluster-classes.bin`, format `G3CC`) from the
//! vendored Unicode 17.0 UCD files.
//!
//! Includes a fresh byte-level reader (`check_structure`) that shares no
//! structures with the writer, plus all 17 codepoint pins and `--check` mode.

use std::fs;
use std::path::Path;
use std::process::ExitCode;

use clap::Args;

use crate::paths::root as workspace_root;

/// CLI flags for `cluster-table` (replacing `tools/gen_cluster_table.py [--check]`).
#[derive(Args, Debug, Clone)]
pub(crate) struct ClusterTableArgs {
    /// Rebuild in memory, byte-compare against the committed file, and re-assert structure.
    #[arg(long)]
    pub check: bool,
}

pub(crate) const MAGIC: u32 = 0x4343_3347; // 'G3CC'
pub(crate) const VERSION: u32 = 1;
pub(crate) const HEADER_WORDS: usize = 10;
pub(crate) const HEADER_BYTES: usize = HEADER_WORDS * 4;
pub(crate) const UCD_MAJOR: u32 = 17;
pub(crate) const UCD_MINOR: u32 = 0;

pub(crate) const BIT_EXTEND: u32 = 0;
pub(crate) const BIT_ZWJ: u32 = 1;
pub(crate) const BIT_REGIONAL_INDICATOR: u32 = 2;
pub(crate) const BIT_CONTROL: u32 = 3;
pub(crate) const BIT_PREPEND: u32 = 4;
pub(crate) const BIT_SPACINGMARK: u32 = 5;
pub(crate) const BIT_HANGUL_L: u32 = 6;
pub(crate) const BIT_HANGUL_V: u32 = 7;
pub(crate) const BIT_HANGUL_T: u32 = 8;
pub(crate) const BIT_HANGUL_LV: u32 = 9;
pub(crate) const BIT_HANGUL_LVT: u32 = 10;
pub(crate) const BIT_EXTENDED_PICTOGRAPHIC: u32 = 11;
pub(crate) const BIT_EMOJI_MODIFIER: u32 = 12;
pub(crate) const BIT_EMOJI_COMPONENT: u32 = 13;
pub(crate) const BIT_EMOJI_MODIFIER_BASE: u32 = 14;
pub(crate) const CLASS_BIT_COUNT: u32 = 15;

pub(crate) const MAX_CP: u32 = 0x10_FFFF;

#[derive(Clone, Copy)]
enum UcdKind {
    GraphemeBreak,
    EmojiData,
}

fn map_property(kind: UcdKind, prop: &str) -> Result<Option<u32>, ()> {
    match kind {
        UcdKind::GraphemeBreak => match prop {
            "Control" | "CR" | "LF" => Ok(Some(BIT_CONTROL)),
            "Extend" => Ok(Some(BIT_EXTEND)),
            "ZWJ" => Ok(Some(BIT_ZWJ)),
            "Regional_Indicator" => Ok(Some(BIT_REGIONAL_INDICATOR)),
            "Prepend" => Ok(Some(BIT_PREPEND)),
            "SpacingMark" => Ok(Some(BIT_SPACINGMARK)),
            "L" => Ok(Some(BIT_HANGUL_L)),
            "V" => Ok(Some(BIT_HANGUL_V)),
            "T" => Ok(Some(BIT_HANGUL_T)),
            "LV" => Ok(Some(BIT_HANGUL_LV)),
            "LVT" => Ok(Some(BIT_HANGUL_LVT)),
            _ => Err(()),
        },
        UcdKind::EmojiData => match prop {
            "Extended_Pictographic" => Ok(Some(BIT_EXTENDED_PICTOGRAPHIC)),
            "Emoji_Modifier" => Ok(Some(BIT_EMOJI_MODIFIER)),
            "Emoji_Component" => Ok(Some(BIT_EMOJI_COMPONENT)),
            "Emoji_Modifier_Base" => Ok(Some(BIT_EMOJI_MODIFIER_BASE)),
            // Deliberately ignored properties named explicitly so any genuinely
            // new UCD property still triggers a loud refusal.
            "Emoji" | "Emoji_Presentation" => Ok(None),
            _ => Err(()),
        },
    }
}

fn parse_ucd_text(
    file_name: &str,
    text: &str,
    kind: UcdKind,
) -> Result<Vec<(u32, u32, u32)>, String> {
    let mut ranges = Vec::new();
    for (idx, raw) in text.lines().enumerate() {
        let lineno = idx + 1;
        let line = raw.split('#').next().unwrap_or("").trim();
        if line.is_empty() {
            continue;
        }
        let Some((span, prop_raw)) = line.split_once(';') else {
            return Err(format!("ERROR  {file_name}:{lineno}: no ';' in {raw:?}"));
        };
        let prop = prop_raw.trim();
        let span = span.trim();
        let (lo, hi) = if let Some((lo_s, hi_s)) = span.split_once("..") {
            let lo = u32::from_str_radix(lo_s.trim(), 16)
                .map_err(|_| format!("ERROR  {file_name}:{lineno}: bad span in {raw:?}"))?;
            let hi = u32::from_str_radix(hi_s.trim(), 16)
                .map_err(|_| format!("ERROR  {file_name}:{lineno}: bad span in {raw:?}"))?;
            (lo, hi)
        } else {
            let cp = u32::from_str_radix(span, 16)
                .map_err(|_| format!("ERROR  {file_name}:{lineno}: bad span in {raw:?}"))?;
            (cp, cp)
        };
        if lo > hi || hi > MAX_CP {
            return Err(format!(
                "ERROR  {file_name}:{lineno}: codepoint span {lo:#x}..{hi:#x} out of range"
            ));
        }
        match map_property(kind, prop) {
            Ok(Some(bit)) => ranges.push((lo, hi, bit)),
            Ok(None) => {}
            Err(()) => {
                return Err(format!(
                    "ERROR  {file_name}:{lineno}: unknown property {prop:?} — \
                     a UCD revision added or renamed one; say where it goes"
                ));
            }
        }
    }
    Ok(ranges)
}

/// Build the `G3CC` binary blob from the vendored UCD directory under `ucd_dir`.
pub(crate) fn build_from_ucd_dir(ucd_dir: &Path) -> Result<Vec<u8>, String> {
    let gcb_path = ucd_dir.join("GraphemeBreakProperty.txt");
    let emoji_path = ucd_dir.join("emoji-data.txt");
    for p in [&gcb_path, &emoji_path] {
        if !p.exists() {
            return Err(format!(
                "ERROR  {} is missing — the vendored UCD is the input",
                p.display()
            ));
        }
    }
    let gcb_text =
        fs::read_to_string(&gcb_path).map_err(|e| format!("ERROR  {}: {e}", gcb_path.display()))?;
    let emoji_text = fs::read_to_string(&emoji_path)
        .map_err(|e| format!("ERROR  {}: {e}", emoji_path.display()))?;

    build_from_ucd_texts(&gcb_text, &emoji_text)
}

/// Pure in-memory `G3CC` bake from `GraphemeBreakProperty.txt` and `emoji-data.txt` contents.
pub(crate) fn build_from_ucd_texts(gcb_text: &str, emoji_text: &str) -> Result<Vec<u8>, String> {
    // Version pins: the header comments name the revision.
    let gcb_head = gcb_text.lines().next().unwrap_or("");
    let want_gcb = format!("GraphemeBreakProperty-{UCD_MAJOR}.{UCD_MINOR}");
    if !gcb_head.contains(&want_gcb) {
        return Err(format!(
            "ERROR  GraphemeBreakProperty header is {gcb_head:?}, expected {UCD_MAJOR}.{UCD_MINOR}"
        ));
    }
    let want_emoji = format!("Version: {UCD_MAJOR}.{UCD_MINOR}");
    if !emoji_text.lines().take(8).any(|h| h.contains(&want_emoji)) {
        return Err(format!(
            "ERROR  emoji-data header lacks Version: {UCD_MAJOR}.{UCD_MINOR}"
        ));
    }

    let mut bits = vec![0u32; (MAX_CP as usize) + 1];
    for (lo, hi, bit) in parse_ucd_text(
        "GraphemeBreakProperty.txt",
        gcb_text,
        UcdKind::GraphemeBreak,
    )? {
        let mask = 1u32 << bit;
        for slot in &mut bits[(lo as usize)..=(hi as usize)] {
            *slot |= mask;
        }
    }
    for (lo, hi, bit) in parse_ucd_text("emoji-data.txt", emoji_text, UcdKind::EmojiData)? {
        let mask = 1u32 << bit;
        for slot in &mut bits[(lo as usize)..=(hi as usize)] {
            *slot |= mask;
        }
    }

    // Named pins the table must satisfy before any bytes are emitted.
    let pins: [(u32, u32, &str); 16] = [
        (0x200D, 1 << BIT_ZWJ, "ZWJ"),
        (0x1F1E6, 1 << BIT_REGIONAL_INDICATOR, "regional indicator A"),
        (0x1F600, 1 << BIT_EXTENDED_PICTOGRAPHIC, "grinning face"),
        (0xFE0F, 1 << BIT_EXTEND, "VS16"),
        (0xFE0F, 1 << BIT_EMOJI_COMPONENT, "VS16 as emoji component"),
        (
            0x1F3FB,
            (1 << BIT_EXTEND) | (1 << BIT_EMOJI_MODIFIER),
            "light skin tone",
        ),
        (0x20E3, 1 << BIT_EXTEND, "combining enclosing keycap"),
        (
            0x20E3,
            1 << BIT_EMOJI_COMPONENT,
            "keycap as emoji component",
        ),
        (0xE0020, 1 << BIT_EXTEND, "tag space"),
        (
            0xE0020,
            1 << BIT_EMOJI_COMPONENT,
            "tag space as emoji component",
        ),
        (0x0A, 1 << BIT_CONTROL, "LF"),
        (0x0D, 1 << BIT_CONTROL, "CR"),
        (0x1100, 1 << BIT_HANGUL_L, "Hangul choseong kiyeok"),
        (0xAC00, 1 << BIT_HANGUL_LV, "Hangul syllable GA"),
        (0x1F44D, 1 << BIT_EXTENDED_PICTOGRAPHIC, "thumbs up"),
        (
            0x1F44D,
            1 << BIT_EMOJI_MODIFIER_BASE,
            "thumbs up as modifier base",
        ),
    ];
    for (cp, mask, name) in pins {
        let got = bits[cp as usize];
        if (got & mask) != mask {
            return Err(format!(
                "ERROR  pin failed: U+{cp:04X} ({name}) lacks bits {mask:#x} \
                 (has {got:#x}) — the vendored UCD is not the one this table was written against"
            ));
        }
    }
    if bits[0x41] != 0 {
        return Err("ERROR  pin failed: 'A' U+0041 carries class bits (must be Other)".to_string());
    }

    // Coalesce sorted, non-overlapping, maximal equal-bit non-zero ranges.
    let mut ranges: Vec<(u32, u32, u32)> = Vec::new();
    let mut cp = 0usize;
    let max_cp = MAX_CP as usize;
    while cp <= max_cp {
        let b = bits[cp];
        if b == 0 {
            cp += 1;
            continue;
        }
        let start = cp;
        while cp < max_cp && bits[cp + 1] == b {
            cp += 1;
        }
        ranges.push((start as u32, cp as u32, b));
        cp += 1;
    }

    let mut out = Vec::with_capacity(HEADER_BYTES + ranges.len() * 12);
    let header: [u32; HEADER_WORDS] = [
        MAGIC,
        VERSION,
        HEADER_BYTES as u32,
        ranges.len() as u32,
        UCD_MAJOR,
        UCD_MINOR,
        CLASS_BIT_COUNT,
        0,
        0,
        0,
    ];
    for word in header {
        out.extend_from_slice(&word.to_le_bytes());
    }
    for (s, e, b) in ranges {
        out.extend_from_slice(&s.to_le_bytes());
        out.extend_from_slice(&e.to_le_bytes());
        out.extend_from_slice(&b.to_le_bytes());
    }
    Ok(out)
}

fn read_le_u32(data: &[u8], offset: usize) -> Option<u32> {
    let bytes: [u8; 4] = data.get(offset..offset + 4)?.try_into().ok()?;
    Some(u32::from_le_bytes(bytes))
}

/// Independent reader over raw `G3CC` bytes asserting header and range invariants.
pub(crate) fn check_structure(data: &[u8]) -> Result<(), String> {
    if data.len() < HEADER_BYTES {
        return Err("ERROR  cluster-classes.bin: shorter than its header".to_string());
    }
    let magic = read_le_u32(data, 0).unwrap();
    let version = read_le_u32(data, 4).unwrap();
    let header_bytes = read_le_u32(data, 8).unwrap() as usize;
    let n = read_le_u32(data, 12).unwrap() as usize;
    let maj = read_le_u32(data, 16).unwrap();
    let minor = read_le_u32(data, 20).unwrap();
    let nbits = read_le_u32(data, 24).unwrap();

    if magic != MAGIC {
        return Err(format!("ERROR  bad magic {magic:#x}"));
    }
    if version != VERSION {
        return Err(format!("ERROR  version {version}, expected {VERSION}"));
    }
    if (maj, minor) != (UCD_MAJOR, UCD_MINOR) {
        return Err(format!(
            "ERROR  UCD {maj}.{minor}, expected {UCD_MAJOR}.{UCD_MINOR}"
        ));
    }
    if nbits != CLASS_BIT_COUNT {
        return Err(format!(
            "ERROR  {nbits} class bits, expected {CLASS_BIT_COUNT}"
        ));
    }
    let expected_len = n
        .checked_mul(12)
        .and_then(|body| header_bytes.checked_add(body));
    if header_bytes < HEADER_BYTES
        || !header_bytes.is_multiple_of(4)
        || expected_len != Some(data.len())
    {
        return Err("ERROR  byte size disagrees with rangeCount".to_string());
    }

    let mut prev_end: Option<u32> = None;
    let mut prev_bits: u32 = 0;
    for i in 0..n {
        let base = header_bytes + i * 12;
        let s = read_le_u32(data, base).unwrap();
        let e = read_le_u32(data, base + 4).unwrap();
        let b = read_le_u32(data, base + 8).unwrap();
        if s > e || e > MAX_CP {
            return Err(format!("ERROR  range {i} is malformed: ({s:#x}, {e:#x})"));
        }
        if let Some(pe) = prev_end {
            if s <= pe {
                return Err(format!("ERROR  range {i} overlaps or is unsorted"));
            }
            if s == pe + 1 && b == prev_bits {
                return Err(format!(
                    "ERROR  range {i} should have coalesced into its neighbour"
                ));
            }
        }
        if b == 0 || (b >> CLASS_BIT_COUNT) != 0 {
            return Err(format!(
                "ERROR  range {i} carries zero or unknown bits {b:#x}"
            ));
        }
        prev_end = Some(e);
        prev_bits = b;
    }
    Ok(())
}

/// Run `cluster-table` under `repo_root`.
pub(crate) fn run_cluster_table_in(repo_root: &Path, args: &ClusterTableArgs) -> ExitCode {
    let ucd_dir = repo_root.join("tools/vendor/third-party/unicode-ucd");
    let out_path = repo_root.join("assets/atlas/cluster-classes.bin");

    let data = match build_from_ucd_dir(&ucd_dir) {
        Ok(d) => d,
        Err(e) => {
            eprintln!("{e}");
            return ExitCode::from(1);
        }
    };
    if let Err(e) = check_structure(&data) {
        eprintln!("{e}");
        return ExitCode::from(1);
    }
    println!(
        "[gen] {} B, {} ranges, UCD {UCD_MAJOR}.{UCD_MINOR}, {CLASS_BIT_COUNT} class bits",
        data.len(),
        (data.len() - HEADER_BYTES) / 12
    );

    if args.check {
        if !out_path.exists() {
            println!("FAIL  {} does not exist", out_path.display());
            return ExitCode::from(1);
        }
        let committed = match fs::read(&out_path) {
            Ok(b) => b,
            Err(e) => {
                println!("FAIL  could not read {}: {e}", out_path.display());
                return ExitCode::from(1);
            }
        };
        if committed != data {
            println!(
                "FAIL  cluster-classes.bin differs from a fresh bake — regenerate it \
                 (python3 tools/gen_cluster_table.py)"
            );
            return ExitCode::from(1);
        }
        if let Err(e) = check_structure(&committed) {
            eprintln!("{e}");
            return ExitCode::from(1);
        }
        println!("[check] cluster-classes.bin byte-identical to a fresh bake");
        return ExitCode::SUCCESS;
    }

    if let Some(parent) = out_path.parent() {
        if let Err(e) = fs::create_dir_all(parent) {
            eprintln!("FAIL  could not create {}: {e}", parent.display());
            return ExitCode::from(1);
        }
    }
    if let Err(e) = fs::write(&out_path, &data) {
        eprintln!("FAIL  could not write {}: {e}", out_path.display());
        return ExitCode::from(1);
    }
    println!("[done] wrote {}", out_path.display());
    ExitCode::SUCCESS
}

/// CLI entrypoint against the workspace root.
pub(crate) fn run_cluster_table(args: &ClusterTableArgs) -> ExitCode {
    run_cluster_table_in(&workspace_root(), args)
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;

    use super::*;

    struct TempDir(PathBuf);
    impl TempDir {
        fn new(tag: &str) -> Self {
            static COUNTER: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
            let n = COUNTER.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            let dir = std::env::temp_dir().join(format!(
                "glyph-cluster-table-{tag}-{}-{n}",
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

    fn write_le_u32(buf: &mut [u8], word_idx: usize, val: u32) {
        let off = word_idx * 4;
        buf[off..off + 4].copy_from_slice(&val.to_le_bytes());
    }

    #[test]
    fn baked_cluster_table_is_byte_identical_to_committed_artifact() {
        let root = workspace_root();
        let built = build_from_ucd_dir(&root.join("tools/vendor/third-party/unicode-ucd"))
            .expect("cluster table builds from vendored UCD");
        check_structure(&built).expect("freshly baked structure passes");

        let committed = fs::read(root.join("assets/atlas/cluster-classes.bin"))
            .expect("committed cluster-classes.bin reads");
        assert_eq!(
            built, committed,
            "generated assets/atlas/cluster-classes.bin must be 100% byte-identical to committed file"
        );
    }

    #[test]
    fn check_mode_detects_missing_and_corrupted_artifact() {
        let tmp = TempDir::new("check");
        let ucd_dst = tmp.0.join("tools/vendor/third-party/unicode-ucd");
        fs::create_dir_all(&ucd_dst).unwrap();
        for f in ["GraphemeBreakProperty.txt", "emoji-data.txt"] {
            fs::copy(
                workspace_root()
                    .join("tools/vendor/third-party/unicode-ucd")
                    .join(f),
                ucd_dst.join(f),
            )
            .unwrap();
        }

        // Missing -> fails.
        assert_eq!(
            run_cluster_table_in(&tmp.0, &ClusterTableArgs { check: true }),
            ExitCode::from(1)
        );
        // Bake -> succeeds, check -> succeeds.
        assert_eq!(
            run_cluster_table_in(&tmp.0, &ClusterTableArgs { check: false }),
            ExitCode::SUCCESS
        );
        assert_eq!(
            run_cluster_table_in(&tmp.0, &ClusterTableArgs { check: true }),
            ExitCode::SUCCESS
        );

        // Flip one byte in committed file -> check fails.
        let out = tmp.0.join("assets/atlas/cluster-classes.bin");
        let mut bytes = fs::read(&out).unwrap();
        let last = bytes.len() - 1;
        bytes[last] ^= 0x01;
        fs::write(&out, bytes).unwrap();
        assert_eq!(
            run_cluster_table_in(&tmp.0, &ClusterTableArgs { check: true }),
            ExitCode::from(1)
        );
    }

    #[test]
    fn counterfactual_check_structure_rejects_corrupted_headers_and_ranges() {
        let valid =
            build_from_ucd_dir(&workspace_root().join("tools/vendor/third-party/unicode-ucd"))
                .unwrap();

        // Bad magic.
        let mut bad = valid.clone();
        write_le_u32(&mut bad, 0, 0xDEAD_BEEF);
        assert!(check_structure(&bad).unwrap_err().contains("bad magic"));

        // Bad version.
        let mut bad = valid.clone();
        write_le_u32(&mut bad, 1, 99);
        assert!(check_structure(&bad).unwrap_err().contains("version 99"));

        // Bad UCD version.
        let mut bad = valid.clone();
        write_le_u32(&mut bad, 4, 16);
        assert!(check_structure(&bad).unwrap_err().contains("UCD 16.0"));

        // Bad classBitCount.
        let mut bad = valid.clone();
        write_le_u32(&mut bad, 6, 16);
        assert!(check_structure(&bad).unwrap_err().contains("16 class bits"));

        // Truncated body.
        let bad = valid[..valid.len() - 4].to_vec();
        assert!(check_structure(&bad)
            .unwrap_err()
            .contains("byte size disagrees"));

        // Synthetic uncoalesced contiguous equal-bit ranges.
        let mut uncoalesced = Vec::new();
        for w in [
            MAGIC,
            VERSION,
            40,
            2,
            UCD_MAJOR,
            UCD_MINOR,
            CLASS_BIT_COUNT,
            0,
            0,
            0,
        ] {
            uncoalesced.extend_from_slice(&w.to_le_bytes());
        }
        for w in [0x10u32, 0x15, 1, 0x16, 0x20, 1] {
            uncoalesced.extend_from_slice(&w.to_le_bytes());
        }
        assert!(check_structure(&uncoalesced)
            .unwrap_err()
            .contains("coalesced"));

        // Synthetic overlapping / unsorted ranges.
        let mut overlap = Vec::new();
        for w in [
            MAGIC,
            VERSION,
            40,
            2,
            UCD_MAJOR,
            UCD_MINOR,
            CLASS_BIT_COUNT,
            0,
            0,
            0,
        ] {
            overlap.extend_from_slice(&w.to_le_bytes());
        }
        for w in [0x10u32, 0x15, 1, 0x15, 0x20, 2] {
            overlap.extend_from_slice(&w.to_le_bytes());
        }
        assert!(check_structure(&overlap)
            .unwrap_err()
            .contains("overlaps or is unsorted"));

        // Synthetic unknown high bit.
        let mut bad_bits = Vec::new();
        for w in [
            MAGIC,
            VERSION,
            40,
            1,
            UCD_MAJOR,
            UCD_MINOR,
            CLASS_BIT_COUNT,
            0,
            0,
            0,
        ] {
            bad_bits.extend_from_slice(&w.to_le_bytes());
        }
        for w in [0x10u32, 0x15, 1 << CLASS_BIT_COUNT] {
            bad_bits.extend_from_slice(&w.to_le_bytes());
        }
        assert!(check_structure(&bad_bits)
            .unwrap_err()
            .contains("zero or unknown bits"));
    }

    #[test]
    fn counterfactual_ucd_parser_rejects_bad_header_unknown_property_and_broken_pin() {
        let gcb = fs::read_to_string(
            workspace_root().join("tools/vendor/third-party/unicode-ucd/GraphemeBreakProperty.txt"),
        )
        .unwrap();
        let emoji = fs::read_to_string(
            workspace_root().join("tools/vendor/third-party/unicode-ucd/emoji-data.txt"),
        )
        .unwrap();

        // Wrong header version in GraphemeBreakProperty.txt and emoji-data.txt.
        let bad_gcb = gcb.replacen("17.0", "16.0", 1);
        assert!(build_from_ucd_texts(&bad_gcb, &emoji)
            .unwrap_err()
            .contains("GraphemeBreakProperty header"));
        let bad_emoji = emoji.replacen("Version: 17.0", "Version: 16.0", 1);
        assert!(build_from_ucd_texts(&gcb, &bad_emoji)
            .unwrap_err()
            .contains("emoji-data header lacks"));

        // Missing ZWJ pin.
        let without_zwj: String = gcb
            .lines()
            .filter(|l| !l.starts_with("200D"))
            .collect::<Vec<_>>()
            .join("\n");
        assert!(build_from_ucd_texts(&without_zwj, &emoji)
            .unwrap_err()
            .contains("pin failed: U+200D"));

        // Unknown property.
        let unknown_prop = format!("{gcb}\n0042 ; Invented_Property # test\n");
        assert!(build_from_ucd_texts(&unknown_prop, &emoji)
            .unwrap_err()
            .contains("unknown property"));

        // Malformed line lacking ';'.
        let no_semi = format!("{gcb}\n0042 Extend\n");
        assert!(build_from_ucd_texts(&no_semi, &emoji)
            .unwrap_err()
            .contains("no ';'"));

        // Broken 'A' pin: mark U+0041 as Extend.
        let polluted_a = format!("{gcb}\n0041 ; Extend # pollute A\n");
        assert!(build_from_ucd_texts(&polluted_a, &emoji)
            .unwrap_err()
            .contains("'A' U+0041 carries class bits"));
    }
}
