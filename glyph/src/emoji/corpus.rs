//! Generate and verify the cluster-mode emoji corpora from `assets/atlas/codepoints.bin`.
//!
//! Port of `tools/gen_emoji_corpus.py`. Reads the v2 sequence section of `codepoints.bin`
//! directly (no shared code with the JS atlas exporter) and produces:
//!
//! - `native/fixtures/emoji-corpus-small.txt` — curated quick check with every assertion
//!   pinned against the table at bake time.
//! - `native/fixtures/emoji-corpus-large.txt` — every sequence in the table exactly once,
//!   grouped by sequence class, plus stays-pieces and beside-code sections.
//!
//! Supports `--check` (in-memory rebuild + byte-compare, non-zero on drift) and
//! `--check-render` (diff `glyph3d-native --render-file` record/instance counts against
//! the simulator on the calibration fixture and both corpora in `leader` and `cluster` modes).

use clap::Args;
use regex::Regex;
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, ExitCode};
use std::sync::atomic::{AtomicU64, Ordering};

use crate::emoji::sheet::atomic_write;

pub(crate) const MAGIC_G3CP: u32 = 0x5043_3347;
pub(crate) const FLAG_MISSING: u32 = 1;

const ZWJ: u32 = 0x200D;
const VS15: u32 = 0xFE0E;
const VS16: u32 = 0xFE0F;
const KEYCAP: u32 = 0x20E3;
const RI_LO: u32 = 0x1F1E6;
const RI_HI: u32 = 0x1F1FF;
const TONE_LO: u32 = 0x1F3FB;
const TONE_HI: u32 = 0x1F3FF;
const TAG_LO: u32 = 0xE0020;
const TAG_HI: u32 = 0xE007F;

/// `👨 👩 🧑 👦 👧 👶`
const PERSONS: &[u32] = &[0x1F468, 0x1F469, 0x1F9D1, 0x1F466, 0x1F467, 0x1F476];
/// `❤ 💋`
const HEARTS: &[u32] = &[0x2764, 0x1F48B];

/// Pinned answers for `native/fixtures/emoji-cluster-view.txt`: `(codepoints, cells, missing)`.
pub(crate) const CALIBRATION_LEADER: (usize, usize, usize) = (406, 400, 6);
pub(crate) const CALIBRATION_CLUSTER: (usize, usize, usize) = (403, 375, 0);

/// Default repo paths.
pub(crate) fn default_codepoints_path() -> PathBuf {
    crate::paths::root().join("assets/atlas/codepoints.bin")
}
pub(crate) fn default_small_path() -> PathBuf {
    crate::paths::root().join("native/fixtures/emoji-corpus-small.txt")
}
pub(crate) fn default_large_path() -> PathBuf {
    crate::paths::root().join("native/fixtures/emoji-corpus-large.txt")
}
pub(crate) fn default_calibration_path() -> PathBuf {
    crate::paths::root().join("native/fixtures/emoji-cluster-view.txt")
}

/// Arguments for the `emoji-corpus` generator / verifier command.
#[derive(Args, Debug, Default, Clone)]
pub(crate) struct EmojiCorpusArgs {
    /// Rebuild in memory, byte-compare against the committed fixtures; write nothing;
    /// exit non-zero on drift.
    #[arg(long)]
    pub(crate) check: bool,
    /// Render the calibration fixture and both corpora in `leader` and `cluster` modes
    /// with `glyph3d-native` and diff its loaded counts against the simulator.
    #[arg(long)]
    pub(crate) check_render: bool,
    /// Override `codepoints.bin` path (defaults to `assets/atlas/codepoints.bin`).
    #[arg(long)]
    pub(crate) codepoints: Option<PathBuf>,
    /// Override small corpus output path.
    #[arg(long)]
    pub(crate) small: Option<PathBuf>,
    /// Override large corpus output path.
    #[arg(long)]
    pub(crate) large: Option<PathBuf>,
}

/// Cluster mode for [`simulate`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum ClusterMode {
    Leader,
    Cluster,
}

impl ClusterMode {
    pub(crate) fn as_str(self) -> &'static str {
        match self {
            Self::Leader => "leader",
            Self::Cluster => "cluster",
        }
    }
}

/// `fold.rs::is_static_zero_cp`, verbatim ranges.
pub(crate) fn is_static_zero(cp: u32) -> bool {
    cp == ZWJ || (0xFE00..=VS16).contains(&cp) || (TAG_LO..=TAG_HI).contains(&cp)
}

fn is_ri(cp: u32) -> bool {
    (RI_LO..=RI_HI).contains(&cp)
}

fn is_tone(cp: u32) -> bool {
    (TONE_LO..=TONE_HI).contains(&cp)
}

fn is_tag(cp: u32) -> bool {
    (TAG_LO..=TAG_HI).contains(&cp)
}

fn is_person(cp: u32) -> bool {
    PERSONS.contains(&cp)
}

fn is_heart(cp: u32) -> bool {
    HEARTS.contains(&cp)
}

/// Reader for `assets/atlas/codepoints.bin` v2 (`G3CP`).
#[derive(Clone, Debug)]
pub(crate) struct Trie {
    words: Vec<u32>,
    block_shift: u32,
    block_index_len: u32,
    entry_stride: u32,
    pub(crate) seq_count: usize,
    pub(crate) seq_max: usize,
    seq_off: usize,
}

impl Trie {
    pub(crate) fn from_bytes(data: &[u8]) -> Result<Self, String> {
        if !data.len().is_multiple_of(4) {
            return Err("ERROR  codepoints.bin: not a u32 word stream".to_string());
        }
        let mut words = Vec::with_capacity(data.len() / 4);
        for chunk in data.as_chunks::<4>().0 {
            words.push(u32::from_le_bytes(*chunk));
        }
        if words.len() < 17 {
            return Err("ERROR  codepoints.bin: truncated v2 header".to_string());
        }
        if words[0] != MAGIC_G3CP {
            return Err(format!("ERROR  bad magic {:#x}, expected G3CP", words[0]));
        }
        if words[1] != 2 || words[2] != 68 {
            return Err(format!(
                "ERROR  version {} headerBytes {} — the v2 sections are a v2 header",
                words[1], words[2]
            ));
        }
        let block_shift = words[3];
        let block_index_len = words[4];
        let block_count = words[5];
        let entry_stride = words[6];
        let seq_count = words[12] as usize;
        let seq_max = words[13] as usize;
        let seq_off = words[14] as usize;
        if block_shift != 8 || entry_stride != 4 {
            return Err("ERROR  block geometry moved; FORMAT.md says 8/4".to_string());
        }
        let blocks_words = (block_count as usize)
            .checked_mul(1usize << block_shift)
            .and_then(|n| n.checked_mul(entry_stride as usize))
            .ok_or_else(|| "ERROR  codepoints.bin: block table size overflow".to_string())?;
        let min_words = 17usize
            .checked_add(block_index_len as usize)
            .and_then(|n| n.checked_add(blocks_words))
            .ok_or_else(|| "ERROR  codepoints.bin: header/table size overflow".to_string())?;
        if min_words > words.len() {
            return Err("ERROR  codepoints.bin: block table extends past EOF".to_string());
        }
        Ok(Self {
            words,
            block_shift,
            block_index_len,
            entry_stride,
            seq_count,
            seq_max,
            seq_off,
        })
    }

    /// `(slot, advance_fu, height_fu, flags)` — the two dependent loads.
    pub(crate) fn lookup(&self, cp: u32) -> (u32, u32, u32, u32) {
        let block = if cp <= 0x10_FFFF {
            self.words
                .get(17 + (cp >> self.block_shift) as usize)
                .copied()
                .unwrap_or(0)
        } else {
            0
        };
        let e = 17
            + self.block_index_len as usize
            + (((block << self.block_shift) | (cp & 0xFF)) as usize) * self.entry_stride as usize;
        match self.words.get(e..e + 4) {
            Some(s) => (s[0], s[1], s[2], s[3]),
            None => (0, 0, 0, FLAG_MISSING),
        }
    }

    /// Read and validate every sequence entry `[slot, len, cp_0..cp_{len-1}]`.
    pub(crate) fn sequences(&self) -> Result<Vec<(u32, Vec<u32>)>, String> {
        let stride = 2 + self.seq_max;
        let needed = self
            .seq_off
            .checked_add(self.seq_count.saturating_mul(stride))
            .ok_or_else(|| "ERROR  sequence section offset overflow".to_string())?;
        if needed > self.words.len() {
            return Err("ERROR  sequence section extends past EOF".to_string());
        }
        let mut out = Vec::with_capacity(self.seq_count);
        let mut seen: HashSet<Vec<u32>> = HashSet::with_capacity(self.seq_count);
        for i in 0..self.seq_count {
            let o = self.seq_off + i * stride;
            let slot = self.words[o];
            let ln = self.words[o + 1] as usize;
            if !(2..=self.seq_max).contains(&ln) {
                return Err(format!(
                    "ERROR  sequence {i}: len {ln} outside 2..{}",
                    self.seq_max
                ));
            }
            let cps = self.words[o + 2..o + 2 + ln].to_vec();
            if !seen.insert(cps.clone()) {
                return Err(
                    "ERROR  duplicate sequence keys — the fold's last-writer-wins tie is not a corpus"
                        .to_string(),
                );
            }
            out.push((slot, cps));
        }
        Ok(out)
    }
}

/// `text.rs`'s cluster probe, verbatim: longest table prefix of the FE0F-normalized key;
/// VS15 and newline break the candidate; returned `covered` counts source codepoints
/// including skipped VS16s.
pub(crate) fn probe(
    cps: &[u32],
    i: usize,
    entries: &HashMap<Vec<u32>, u32>,
    seq_first: &HashSet<u32>,
    seq_max: usize,
) -> Option<(u32, usize)> {
    let cp = *cps.get(i)?;
    if !seq_first.contains(&cp) {
        return None;
    }
    let mut key = Vec::with_capacity(seq_max);
    key.push(cp);
    let mut span = 1usize;
    while i + span < cps.len() && key.len() < seq_max {
        let c2 = cps[i + span];
        if c2 == 0x0A || c2 == VS15 {
            break;
        }
        if c2 != VS16 {
            key.push(c2);
        }
        span += 1;
    }
    let max_ln = key.len().min(seq_max);
    for ln in (2..=max_ln).rev() {
        if let Some(&slot) = entries.get(&key[..ln]) {
            let mut covered = 0usize;
            let mut need = ln;
            while need > 0 {
                if cps[i + covered] != VS16 {
                    need -= 1;
                }
                covered += 1;
            }
            return Some((slot, covered));
        }
    }
    None
}

/// Simulate `(codepoints, cells, missing)` in `leader` or `cluster` mode.
pub(crate) fn simulate(
    text: &str,
    mode: ClusterMode,
    trie: &Trie,
    entries: &HashMap<Vec<u32>, u32>,
    seq_first: &HashSet<u32>,
) -> (usize, usize, usize) {
    let cps: Vec<u32> = text.chars().map(u32::from).collect();
    let mut codepoints = 0usize;
    let mut cells = 0usize;
    let mut missing = 0usize;
    let mut i = 0usize;
    while i < cps.len() {
        let cp = cps[i];
        if mode == ClusterMode::Cluster {
            if is_static_zero(cp) {
                i += 1;
                continue;
            }
            if let Some((_, covered)) = probe(&cps, i, entries, seq_first, trie.seq_max) {
                codepoints += covered;
                cells += 1;
                i += covered;
                continue;
            }
        }
        if cp == 0x0A || cp == 0x09 {
            i += 1;
            continue;
        }
        codepoints += 1;
        let (slot, _, _, flags) = trie.lookup(cp);
        if (flags & FLAG_MISSING) != 0 {
            missing += 1;
        } else if slot != 0 {
            cells += 1;
        }
        i += 1;
    }
    (codepoints, cells, missing)
}

fn cps_to_string(cps: &[u32]) -> Result<String, String> {
    let mut out = String::with_capacity(cps.len() * 4);
    for &cp in cps {
        let ch = char::from_u32(cp)
            .ok_or_else(|| format!("ERROR  invalid Unicode scalar U+{cp:04X}"))?;
        out.push(ch);
    }
    Ok(out)
}

fn format_rows(items: &[Vec<u32>], per_row: usize) -> Result<Vec<String>, String> {
    let mut out = Vec::with_capacity(items.len().div_ceil(per_row));
    for chunk in items.chunks(per_row) {
        let mut line = String::new();
        for (idx, seq) in chunk.iter().enumerate() {
            if idx > 0 {
                line.push(' ');
            }
            line.push_str(&cps_to_string(seq)?);
        }
        out.push(line);
    }
    Ok(out)
}

struct Classes {
    keycaps: Vec<Vec<u32>>,
    tags: Vec<Vec<u32>>,
    flags: Vec<Vec<u32>>,
    tones: Vec<Vec<u32>>,
    zwj_tone: Vec<Vec<u32>>,
    zwj: Vec<Vec<u32>>,
    dead: Vec<Vec<u32>>,
}

fn classify(seqs: &[(u32, Vec<u32>)]) -> Result<Classes, String> {
    let mut live: Vec<Vec<u32>> = Vec::new();
    let mut dead: Vec<Vec<u32>> = Vec::new();
    for (_, c) in seqs {
        if is_static_zero(c[0]) {
            dead.push(c.clone());
        } else {
            live.push(c.clone());
        }
    }
    dead.sort();

    let mut keycaps: Vec<Vec<u32>> = live
        .iter()
        .filter(|c| c.contains(&KEYCAP))
        .cloned()
        .collect();
    keycaps.sort();

    let mut tags: Vec<Vec<u32>> = live
        .iter()
        .filter(|c| !c.contains(&KEYCAP) && c.iter().copied().any(is_tag))
        .cloned()
        .collect();
    tags.sort();

    let mut flags: Vec<Vec<u32>> = live
        .iter()
        .filter(|c| c.len() == 2 && c.iter().copied().all(is_ri))
        .cloned()
        .collect();
    flags.sort();

    let mut tones: Vec<Vec<u32>> = live
        .iter()
        .filter(|c| c.iter().copied().any(is_tone) && !c.contains(&ZWJ))
        .cloned()
        .collect();
    tones.sort();

    let mut zwj_tone: Vec<Vec<u32>> = live
        .iter()
        .filter(|c| c.contains(&ZWJ) && c.iter().copied().any(is_tone))
        .cloned()
        .collect();
    zwj_tone.sort();

    let mut zwj: Vec<Vec<u32>> = live
        .iter()
        .filter(|c| {
            c.contains(&ZWJ)
                && !c.iter().copied().any(is_tone)
                && !c.contains(&KEYCAP)
                && !c.iter().copied().any(is_tag)
        })
        .cloned()
        .collect();
    zwj.sort();

    let total = keycaps.len()
        + tags.len()
        + flags.len()
        + tones.len()
        + zwj_tone.len()
        + zwj.len()
        + dead.len();
    if total != seqs.len() {
        return Err(format!(
            "ERROR  class partition {total} != {} sequences — a class overlap",
            seqs.len()
        ));
    }

    Ok(Classes {
        keycaps,
        tags,
        flags,
        tones,
        zwj_tone,
        zwj,
        dead,
    })
}

fn group_by_tone(seqs: &[Vec<u32>]) -> BTreeMap<Vec<u32>, Vec<Vec<u32>>> {
    let mut groups: BTreeMap<Vec<u32>, Vec<Vec<u32>>> = BTreeMap::new();
    for c in seqs {
        let key: Vec<u32> = c.iter().copied().filter(|&x| !is_tone(x)).collect();
        groups.entry(key).or_default().push(c.clone());
    }
    groups
}

fn unlisted_chains(
    entries: &HashMap<Vec<u32>, u32>,
    seq_first: &HashSet<u32>,
    seq_max: usize,
) -> Result<Vec<Vec<u32>>, String> {
    let candidates = [
        (0x1F680u32, 0x1F30Du32),
        (0x1F422, 0x1F40D),
        (0x1F388, 0x1F335),
        (0x1F3D6, 0x1F32E),
        (0x1F98A, 0x1F30E),
        (0x1F427, 0x1F32D),
    ];
    let mut out = Vec::new();
    for (cpa, cpb) in candidates {
        let chain = vec![cpa, ZWJ, cpb];
        if !seq_first.contains(&cpa) && probe(&chain, 0, entries, seq_first, seq_max).is_none() {
            out.push(chain);
        }
    }
    if out.len() < 2 {
        return Err(
            "ERROR  unlisted-chain candidates exhausted — the table grew them all".to_string(),
        );
    }
    Ok(out)
}

fn not_a_flag(entries: &HashMap<Vec<u32>, u32>) -> Result<Vec<u32>, String> {
    for a in RI_LO..=RI_HI {
        for b in RI_LO..=RI_HI {
            let pair = vec![a, b];
            if !entries.contains_key(&pair) {
                return Ok(pair);
            }
        }
    }
    Err("ERROR  every RI pair is in the table".to_string())
}

fn build_small(
    trie: &Trie,
    entries: &HashMap<Vec<u32>, u32>,
    seq_first: &HashSet<u32>,
    classes: &Classes,
) -> Result<String, String> {
    let resolves = |text: &str| -> Option<(u32, usize)> {
        let cps: Vec<u32> = text.chars().map(u32::from).collect();
        probe(&cps, 0, entries, seq_first, trie.seq_max)
    };

    let pick = |what: &str, cands: &[&[u32]]| -> Result<Vec<u32>, String> {
        for &c in cands {
            if entries.contains_key(c) {
                return Ok(c.to_vec());
            }
        }
        Err(format!(
            "ERROR  {what}: none of the curated picks is in the table"
        ))
    };

    let toned = |c: &[u32]| -> Result<Vec<Vec<u32>>, String> {
        let mut row = Vec::with_capacity(6);
        row.push(c.to_vec());
        for t in TONE_LO..=TONE_HI {
            let mut v = Vec::with_capacity(c.len() + 1);
            v.push(c[0]);
            v.push(t);
            v.extend_from_slice(&c[1..]);
            row.push(v);
        }
        let missing: Vec<&Vec<u32>> = row.iter().filter(|r| !entries.contains_key(*r)).collect();
        if !missing.is_empty() {
            let desc = missing
                .iter()
                .map(|m| {
                    m.iter()
                        .map(|x| format!("U+{x:04X}"))
                        .collect::<Vec<_>>()
                        .join(" ")
                })
                .collect::<Vec<_>>()
                .join(", ");
            return Err(format!(
                "ERROR  {:?}: tone variants missing from the table: {desc}",
                cps_to_string(c)?
            ));
        }
        Ok(row)
    };

    let fams = vec![
        pick(
            "family man-woman-girl",
            &[&[0x1F468, ZWJ, 0x1F469, ZWJ, 0x1F467]],
        )?,
        pick(
            "family man-woman-girl-boy",
            &[&[0x1F468, ZWJ, 0x1F469, ZWJ, 0x1F467, ZWJ, 0x1F466]],
        )?,
        pick(
            "family man-man-boy",
            &[&[0x1F468, ZWJ, 0x1F468, ZWJ, 0x1F466]],
        )?,
        pick(
            "family woman-woman-girl",
            &[&[0x1F469, ZWJ, 0x1F469, ZWJ, 0x1F467]],
        )?,
    ];
    let fa = pick("flag CA", &[&[0x1F1E8, 0x1F1E6]])?;
    let fb = pick("flag JP", &[&[0x1F1EF, 0x1F1F5]])?;
    let fc = pick("flag US", &[&[0x1F1FA, 0x1F1F8]])?;
    let heart = pick("heart on fire", &[&[0x2764, ZWJ, 0x1F525]])?;
    let couple = pick(
        "couple with heart",
        &[
            &[0x1F469, ZWJ, 0x2764, ZWJ, 0x1F468],
            &[0x1F468, ZWJ, 0x2764, ZWJ, 0x1F469],
        ],
    )?;
    let role_base = pick(
        "a toned role",
        &[
            &[0x1F9D1, ZWJ, 0x1F4BB],
            &[0x1F468, ZWJ, 0x1F680],
            &[0x1F469, ZWJ, 0x1F373],
        ],
    )?;
    let tone_row = toned(&role_base)?;

    let mut skin_row: Option<(u32, Vec<Vec<u32>>)> = None;
    for base in [0x1F44Du32, 0x1F44B, 0x1F44F, 0x1F64F, 0x261D] {
        let variants: Vec<Vec<u32>> = (TONE_LO..=TONE_HI).map(|t| vec![base, t]).collect();
        if variants.iter().all(|v| entries.contains_key(v)) {
            let (slot, _, _, fl) = trie.lookup(base);
            if slot != 0 && (fl & FLAG_MISSING) == 0 {
                skin_row = Some((base, variants));
                break;
            }
        }
    }
    let Some((base_cp, skin_variants)) = skin_row else {
        return Err("ERROR  no curated modifier base with a bitmap and all five tones".to_string());
    };
    let base_char = cps_to_string(&[base_cp])?;
    let tone_variants = join_seqs(&skin_variants, " ")?;

    let nf = not_a_flag(entries)?;
    if resolves(&cps_to_string(&nf)?).is_some() {
        return Err("ERROR  the not-a-flag pair now resolves".to_string());
    }
    let mut triplet = fc.clone();
    triplet.push(fc[1]);
    if resolves(&cps_to_string(&triplet)?) != Some((entries[&fc], 2)) {
        return Err("ERROR  triplet no longer resolves as flag + lone RI".to_string());
    }

    let mut overlong = fams[1].clone();
    overlong.push(ZWJ);
    overlong.push(0x1F467);
    let hit = resolves(&cps_to_string(&overlong)?);
    match hit {
        Some((slot, covered)) if covered < overlong.len() => {
            if slot != entries[&fams[1]] {
                return Err(
                    "ERROR  over-long chain: the winning prefix is not the full family".to_string(),
                );
            }
        }
        _ => {
            return Err("ERROR  over-long chain: expected a strict-prefix win".to_string());
        }
    }

    let bare_keycap = classes
        .keycaps
        .iter()
        .find(|c| c[0] == 0x31)
        .ok_or_else(|| "ERROR  no keycap '1' in table".to_string())?;
    if resolves(&cps_to_string(bare_keycap)?).is_none() {
        return Err(
            "ERROR  bare keycap (no VS16) stopped resolving — the table normalizes VS16 out"
                .to_string(),
        );
    }
    let vs15_keycap = cps_to_string(&[u32::from('1'), VS15, KEYCAP])?;
    if resolves(&vs15_keycap).is_some() {
        return Err("ERROR  VS15 no longer breaks the keycap probe".to_string());
    }

    let mut heart_vs16 = Vec::with_capacity(heart.len() + 1);
    heart_vs16.push(heart[0]);
    heart_vs16.push(VS16);
    heart_vs16.extend_from_slice(&heart[1..]);
    let h_off = resolves(&cps_to_string(&heart)?);
    let h_on = resolves(&cps_to_string(&heart_vs16)?);
    match (h_off, h_on) {
        (Some((s0, _)), Some((s1, _))) if s0 == s1 => {}
        (Some(_), Some(_)) => {
            return Err(
                "ERROR  VS16 on/off resolve to different slots — normalization moved".to_string(),
            );
        }
        _ => {
            return Err("ERROR  heart chain fails with or without its VS16".to_string());
        }
    }

    let unlisted = unlisted_chains(entries, seq_first, trie.seq_max)?;
    let lone_zwj = format!(
        "a{}b a{}b",
        char::from_u32(ZWJ).unwrap(),
        char::from_u32(VS16).unwrap()
    );
    let lone_tones: String = (TONE_LO..=TONE_HI)
        .map(|c| char::from_u32(c).unwrap())
        .collect();

    let keycap_prefix = &classes.keycaps[..classes.keycaps.len().min(4)];
    let lines = vec![
        "# emoji corpus — SMALL — the quick cluster check (generated: tools/gen_emoji_corpus.py)."
            .to_string(),
        "# cluster mode: every sequence on a resolve line is ONE glyph (a double-width cell)."
            .to_string(),
        "# leader mode: the same lines show the pieces. The field: emoji-corpus-large.txt."
            .to_string(),
        String::new(),
        format!("family: {}", join_seqs(&fams, " ")?),
        format!(
            "flag: {} {} {}  not-a-flag-pair: {}  triplet (flag + lone RI): {}",
            cps_to_string(&fa)?,
            cps_to_string(&fb)?,
            cps_to_string(&fc)?,
            cps_to_string(&nf)?,
            cps_to_string(&triplet)?,
        ),
        format!(
            "skin tone: {base_char} then its five tones: {tone_variants}  \
             lone modifiers (no base — swatches): {lone_tones}"
        ),
        format!("role + tones: {}", join_seqs(&tone_row, " ")?),
        format!(
            "keycap: {}  bare (no VS16, same slot): {}  VS15-broken: {vs15_keycap}",
            join_seqs(keycap_prefix, " ")?,
            cps_to_string(bare_keycap)?,
        ),
        format!("tag flags: {}", join_seqs(&classes.tags, " ")?),
        format!(
            "couple: {}  heart chain: {}",
            cps_to_string(&couple)?,
            cps_to_string(&heart)?,
        ),
        format!(
            "VS16 on/off, one slot: {} {}",
            cps_to_string(&heart)?,
            cps_to_string(&heart_vs16)?,
        ),
        format!(
            "over-long chain (the full family wins, then a lone girl): {}",
            cps_to_string(&overlong)?,
        ),
        format!(
            "unlisted chains, stay pieces: {}",
            join_seqs(&unlisted, " ")?
        ),
        format!("lone ZWJ / VS16, zero-width: {lone_zwj}"),
        format!(
            "adjacent clusters, no spaces: {}{}{}{}{}",
            cps_to_string(&fa)?,
            cps_to_string(&fb)?,
            cps_to_string(&fams[1])?,
            cps_to_string(&skin_variants[2])?,
            cps_to_string(bare_keycap)?,
        ),
        format!(
            "code beside clusters: fn main() {{ let f = \"{}\"; }} // {} {}",
            cps_to_string(&fams[0])?,
            cps_to_string(&fa)?,
            cps_to_string(&tone_row[0])?,
        ),
        String::new(),
    ];
    Ok(lines.join("\n"))
}

fn build_large(
    trie: &Trie,
    entries: &HashMap<Vec<u32>, u32>,
    seq_first: &HashSet<u32>,
    classes: &Classes,
) -> Result<String, String> {
    let mut role_rows: Vec<Vec<Vec<u32>>> = Vec::new();
    let mut consumed: BTreeSet<Vec<u32>> = BTreeSet::new();
    let zwj_set: BTreeSet<Vec<u32>> = classes.zwj.iter().cloned().collect();

    let mut grouped_zwj_tone: Vec<(Vec<u32>, Vec<Vec<u32>>)> =
        group_by_tone(&classes.zwj_tone).into_iter().collect();
    grouped_zwj_tone.sort_by(|(ka, _), (kb, _)| {
        let ta = &ka[ka.len().min(2)..];
        let tb = &kb[kb.len().min(2)..];
        ta.cmp(tb).then_with(|| ka.cmp(kb))
    });
    for (key, mut variants) in grouped_zwj_tone {
        let mut row = Vec::new();
        if zwj_set.contains(&key) {
            row.push(key.clone());
            consumed.insert(key);
        }
        variants.sort();
        row.extend(variants);
        role_rows.push(row);
    }

    let remaining: Vec<Vec<u32>> = zwj_set.difference(&consumed).cloned().collect();
    let families: Vec<Vec<u32>> = remaining
        .iter()
        .filter(|c| c.iter().all(|&x| is_person(x) || x == ZWJ))
        .cloned()
        .collect();
    let fam_set: BTreeSet<Vec<u32>> = families.iter().cloned().collect();
    let couples: Vec<Vec<u32>> = remaining
        .iter()
        .filter(|c| !fam_set.contains(*c) && c.iter().copied().any(is_heart))
        .cloned()
        .collect();
    let couple_set: BTreeSet<Vec<u32>> = couples.iter().cloned().collect();
    let others: Vec<Vec<u32>> = remaining
        .iter()
        .filter(|c| !fam_set.contains(*c) && !couple_set.contains(*c))
        .cloned()
        .collect();

    let target_fam = vec![0x1F468u32, ZWJ, 0x1F469, ZWJ, 0x1F467];
    let fam0 = families
        .iter()
        .find(|c| **c == target_fam)
        .or_else(|| families.first())
        .ok_or_else(|| "ERROR  no family sequences in table".to_string())?;

    let emitted = classes.keycaps.len()
        + classes.tags.len()
        + classes.flags.len()
        + classes.tones.len()
        + classes.zwj_tone.len()
        + consumed.len()
        + families.len()
        + couples.len()
        + others.len()
        + classes.dead.len();
    if emitted != trie.seq_count {
        return Err(format!(
            "ERROR  coverage {emitted} != {}: the large corpus must carry every sequence exactly once",
            trie.seq_count
        ));
    }

    let mut out: Vec<String> = vec![
        "# emoji corpus — LARGE — the pattern-match field (generated: tools/gen_emoji_corpus.py)."
            .to_string(),
        format!(
            "# Every one of the table's {} sequences appears exactly once (asserted at bake).",
            trie.seq_count
        ),
        "# cluster mode: each is ONE glyph. leader mode: each is its pieces.".to_string(),
        "# 1 flags · 2 keycaps · 3 tag flags · 4 base x five tones · 5 roles x tones".to_string(),
        "# (plain form first when the font has it) · 6 families · 7 couples & hearts ·".to_string(),
        "# 8 remaining chains · 9 VS16 on/off · 10 stays pieces · 11 beside code.".to_string(),
        String::new(),
        "######################## 1. flags — every RI pair in the table ########################"
            .to_string(),
    ];
    out.extend(format_rows(&classes.flags, 10)?);
    out.push(String::new());
    out.push("######################## 2. keycaps ########################".to_string());
    out.extend(format_rows(&classes.keycaps, 12)?);
    out.push(String::new());
    out.push("######################## 3. tag flags ########################".to_string());
    out.extend(format_rows(&classes.tags, 5)?);
    out.push(String::new());
    out.push(
        "########### 4. base x five tones (the bare base leads each row) ###########".to_string(),
    );

    for (key, mut variants) in group_by_tone(&classes.tones) {
        if key.len() != 1 {
            return Err(format!(
                "ERROR  tone group keyed by {key:?} — expected a lone base codepoint"
            ));
        }
        let (slot, _, _, fl) = trie.lookup(key[0]);
        if slot == 0 || (fl & FLAG_MISSING) != 0 {
            return Err(format!(
                "ERROR  tone base U+{:04X} has no bitmap to lead its row",
                key[0]
            ));
        }
        variants.sort();
        out.push(format!(
            "{} {}",
            cps_to_string(&key)?,
            join_seqs(&variants, " ")?
        ));
    }

    out.push(String::new());
    out.push(
        "########### 5. roles x tones (same role adjacent, plain form first) ###########"
            .to_string(),
    );
    for row in &role_rows {
        out.extend(format_rows(row, 10)?);
    }

    out.push(String::new());
    out.push("######################## 6. families ########################".to_string());
    out.extend(format_rows(&families, 8)?);
    out.push(String::new());
    out.push("######################## 7. couples & hearts ########################".to_string());
    out.extend(format_rows(&couples, 8)?);
    out.push(String::new());
    out.push("######################## 8. remaining chains ########################".to_string());
    out.extend(format_rows(&others, 8)?);
    out.push(String::new());
    out.push("############ 9. VS16 on/off — one slot either way ############".to_string());

    let s9_c0 = classes
        .keycaps
        .first()
        .ok_or_else(|| "ERROR  no keycap sequences in table".to_string())?;
    let s9_c1 = couples
        .first()
        .or_else(|| classes.keycaps.get(1))
        .ok_or_else(|| "ERROR  no couple or second keycap sequence in table".to_string())?;
    let s9_c2 = others
        .first()
        .or_else(|| classes.keycaps.get(2))
        .ok_or_else(|| "ERROR  no remaining or third keycap sequence in table".to_string())?;
    for c in [s9_c0, s9_c1, s9_c2] {
        let mut with_vs16 = Vec::with_capacity(c.len() + 1);
        with_vs16.push(c[0]);
        with_vs16.push(VS16);
        with_vs16.extend_from_slice(&c[1..]);
        out.push(format!(
            "{}   {}",
            cps_to_string(c)?,
            cps_to_string(&with_vs16)?
        ));
    }

    out.push(String::new());
    out.push(
        "########### 10. stays pieces (asserted non-resolving at bake) ###########".to_string(),
    );
    let nf = not_a_flag(entries)?;
    if classes.flags.len() < 3 {
        return Err("ERROR  fewer than 3 flag sequences in table".to_string());
    }
    let ri_run = format!(
        "{}{}{}",
        cps_to_string(&classes.flags[0])?,
        cps_to_string(&classes.flags[1])?,
        cps_to_string(&[classes.flags[2][0]])?,
    );
    let ri_cps: Vec<u32> = ri_run.chars().map(u32::from).collect();
    if probe(&ri_cps, 0, entries, seq_first, trie.seq_max) != Some((entries[&classes.flags[0]], 2))
        || probe(&ri_cps, 2, entries, seq_first, trie.seq_max)
            != Some((entries[&classes.flags[1]], 2))
        || probe(&ri_cps, 4, entries, seq_first, trie.seq_max).is_some()
    {
        return Err("ERROR  the RI run of 5 no longer resolves as flag + flag + lone".to_string());
    }
    let unlisted = unlisted_chains(entries, seq_first, trie.seq_max)?;
    let lone_zwj = format!(
        "a{}b a{}b",
        char::from_u32(ZWJ).unwrap(),
        char::from_u32(VS16).unwrap()
    );
    let vs15_keycap = cps_to_string(&[u32::from('1'), VS15, KEYCAP])?;
    let vs15_cps: Vec<u32> = vs15_keycap.chars().map(u32::from).collect();
    if probe(&vs15_cps, 0, entries, seq_first, trie.seq_max).is_some() {
        return Err("ERROR  VS15 no longer breaks the keycap probe".to_string());
    }
    let lone_tones: String = (TONE_LO..=TONE_HI)
        .map(|c| char::from_u32(c).unwrap())
        .collect();
    let role_row0 = role_rows
        .first()
        .ok_or_else(|| "ERROR  no toned role rows in table".to_string())?;

    out.push(format!(
        "not-a-flag-pair: {}   RI singleton: {}   RI run of 5 (two flags + a lone): {ri_run}",
        cps_to_string(&nf)?,
        char::from_u32(RI_LO).unwrap(),
    ));
    out.push(format!("unlisted chains: {}", join_seqs(&unlisted, " ")?));
    out.push(format!("lone modifiers: {lone_tones}"));
    out.push(format!(
        "VS15-broken keycap: {vs15_keycap}   lone ZWJ / VS16: {lone_zwj}"
    ));
    out.push(format!(
        "dead table entries (a static-zero head never probes): {}",
        join_seqs(&classes.dead, " ")?,
    ));
    out.push(String::new());
    out.push("########### 11. beside code ###########".to_string());
    out.push(format!(
        "fn family() -> &'str {{ \"{}\" }}  // one glyph in cluster mode",
        cps_to_string(fam0)?,
    ));
    out.push(format!(
        "let route = \"{}{}\";  // two flags, no spaces",
        cps_to_string(&classes.flags[0])?,
        cps_to_string(&classes.flags[1])?,
    ));
    out.push(format!(
        "// a toned role row in a comment: {}",
        join_seqs(role_row0, " ")?,
    ));
    out.push(String::new());

    Ok(out.join("\n"))
}

fn join_seqs(seqs: &[Vec<u32>], sep: &str) -> Result<String, String> {
    let mut out = String::new();
    for (idx, seq) in seqs.iter().enumerate() {
        if idx > 0 {
            out.push_str(sep);
        }
        out.push_str(&cps_to_string(seq)?);
    }
    Ok(out)
}

/// Build `(small, large)` corpus text from raw `codepoints.bin` bytes.
pub(crate) fn build_from_codepoints_bytes(data: &[u8]) -> Result<(String, String), String> {
    let trie = Trie::from_bytes(data)?;
    let seqs = trie.sequences()?;
    let mut entries: HashMap<Vec<u32>, u32> = HashMap::with_capacity(seqs.len());
    let mut seq_first: HashSet<u32> = HashSet::new();
    for (slot, cps) in &seqs {
        seq_first.insert(cps[0]);
        entries.insert(cps.clone(), *slot);
    }
    let classes = classify(&seqs)?;
    let small = build_small(&trie, &entries, &seq_first, &classes)?;
    let large = build_large(&trie, &entries, &seq_first, &classes)?;
    Ok((small, large))
}

/// Build `(small, large)` corpus text from a `codepoints.bin` file path.
pub(crate) fn build_from_path(codepoints_path: &Path) -> Result<(String, String), String> {
    let data =
        fs::read(codepoints_path).map_err(|e| format!("{}: {e}", codepoints_path.display()))?;
    build_from_codepoints_bytes(&data)
}

/// Parse the renderer's `loaded ...: N views over one buffer, R records → C glyph instances` line.
pub(crate) fn parse_loaded_line(output: &str) -> Option<(usize, usize)> {
    let re = Regex::new(
        r"loaded (\S+): (\d+) views over one buffer, (\d+) records → (\d+) glyph instances",
    )
    .expect("valid static regex");
    let caps = re.captures(output)?;
    let records = caps.get(3)?.as_str().parse::<usize>().ok()?;
    let instances = caps.get(4)?.as_str().parse::<usize>().ok()?;
    Some((records, instances))
}

/// RAII temporary PNG file cleaned up automatically on drop.
struct TempPng(PathBuf);

impl TempPng {
    fn new() -> Self {
        static SEQ: AtomicU64 = AtomicU64::new(0);
        let n = SEQ.fetch_add(1, Ordering::Relaxed);
        let path = std::env::temp_dir().join(format!(
            "glyph-emoji-corpus-check-{}-{n}.png",
            std::process::id()
        ));
        Self(path)
    }
}

impl Drop for TempPng {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.0);
    }
}

/// Port of `gen_emoji_corpus.py --check-render`.
pub(crate) fn check_render_with_paths(
    binary: &Path,
    native_dir: &Path,
    codepoints_path: &Path,
    calibration_path: &Path,
    small_path: &Path,
    large_path: &Path,
) -> Result<(), String> {
    if !binary.exists() {
        return Err(format!(
            "ERROR  {} is missing — cargo build --release first",
            binary.display()
        ));
    }
    let data =
        fs::read(codepoints_path).map_err(|e| format!("{}: {e}", codepoints_path.display()))?;
    let trie = Trie::from_bytes(&data)?;
    let seqs = trie.sequences()?;
    let mut entries: HashMap<Vec<u32>, u32> = HashMap::with_capacity(seqs.len());
    let mut seq_first: HashSet<u32> = HashSet::new();
    for (slot, cps) in &seqs {
        seq_first.insert(cps[0]);
        entries.insert(cps.clone(), *slot);
    }

    let mut failed = false;
    for path in [calibration_path, small_path, large_path] {
        let text = fs::read_to_string(path).map_err(|e| format!("{}: {e}", path.display()))?;
        let fname = path
            .file_name()
            .and_then(|s| s.to_str())
            .unwrap_or("<fixture>");
        let rel = path.strip_prefix(native_dir).unwrap_or(path);
        for mode in [ClusterMode::Leader, ClusterMode::Cluster] {
            let want = simulate(&text, mode, &trie, &entries, &seq_first);
            let tmp = TempPng::new();
            let output = Command::new(binary)
                .arg("--render-file")
                .arg(rel)
                .args(["--frames", "1", "--screenshot"])
                .arg(&tmp.0)
                .args(["--cluster-mode", mode.as_str()])
                .current_dir(native_dir)
                .output()
                .map_err(|e| format!("ERROR  failed to run {}: {e}", binary.display()))?;
            let combined = format!(
                "{}{}",
                String::from_utf8_lossy(&output.stdout),
                String::from_utf8_lossy(&output.stderr)
            );
            let Some(got) = parse_loaded_line(&combined) else {
                println!(
                    "FAIL  {fname} {}: no loaded line in the binary's output",
                    mode.as_str()
                );
                failed = true;
                continue;
            };
            // Records in HyperLayout are one per Unicode codepoint (`text.chars().count()`,
            // matching Python's `len(text)`).
            let sim = (text.chars().count(), want.1);
            let status = if got == sim {
                "ok".to_string()
            } else {
                failed = true;
                format!(
                    "MISMATCH (simulator says records {}, cells {})",
                    sim.0, sim.1
                )
            };
            if path == calibration_path {
                let pinned = match mode {
                    ClusterMode::Leader => CALIBRATION_LEADER,
                    ClusterMode::Cluster => CALIBRATION_CLUSTER,
                };
                if want != pinned {
                    println!(
                        "FAIL  calibration: simulator moved off the known answer {pinned:?} \
                         (now {want:?}) — the fixture or the counter semantics changed"
                    );
                    failed = true;
                }
            }
            println!(
                "  {fname:28} {:8} records {:>6}  cells {:>6}  (simulated missing {:>3})  {status}",
                mode.as_str(),
                got.0,
                got.1,
                want.2,
            );
        }
    }

    if failed {
        println!("check-render: FAIL");
        Err("check-render failed".to_string())
    } else {
        println!("check-render: the simulator and the renderer agree");
        Ok(())
    }
}

/// Core generate-or-check worker parameterized on paths.
pub(crate) fn run_corpus_with_paths(
    codepoints_path: &Path,
    small_path: &Path,
    large_path: &Path,
    check_only: bool,
) -> Result<Vec<String>, String> {
    let (small, large) = build_from_path(codepoints_path)?;
    if check_only {
        let mut errs = Vec::new();
        for (path, fresh) in [(small_path, &small), (large_path, &large)] {
            let fname = path
                .file_name()
                .and_then(|s| s.to_str())
                .unwrap_or("<corpus>");
            let matches = fs::read_to_string(path).is_ok_and(|on_disk| on_disk == *fresh);
            if !matches {
                errs.push(format!(
                    "FAIL  {fname} differs from a fresh bake — regenerate emoji corpora"
                ));
            }
        }
        if !errs.is_empty() {
            return Err(errs.join("\n"));
        }
        Ok(vec![format!(
            "[check] emoji-corpus-small.txt ({} B) + emoji-corpus-large.txt ({} B) \
             byte-identical to a fresh bake",
            small.len(),
            large.len(),
        )])
    } else {
        atomic_write(small_path, small.as_bytes())?;
        atomic_write(large_path, large.as_bytes())?;
        Ok(vec![
            format!(
                "[done] wrote {} ({} B, {} lines)",
                small_path.display(),
                small.len(),
                small.matches('\n').count()
            ),
            format!(
                "[done] wrote {} ({} B, {} lines)",
                large_path.display(),
                large.len(),
                large.matches('\n').count()
            ),
        ])
    }
}

/// CLI entrypoint for generating, checking, or render-checking the emoji corpora.
pub(crate) fn run_emoji_corpus(args: &EmojiCorpusArgs) -> ExitCode {
    let codepoints_path = args
        .codepoints
        .clone()
        .unwrap_or_else(default_codepoints_path);
    let small_path = args.small.clone().unwrap_or_else(default_small_path);
    let large_path = args.large.clone().unwrap_or_else(default_large_path);

    if args.check_render {
        let binary = crate::paths::renderer();
        let native_dir = crate::paths::native();
        let calibration_path = default_calibration_path();
        return match check_render_with_paths(
            &binary,
            &native_dir,
            &codepoints_path,
            &calibration_path,
            &small_path,
            &large_path,
        ) {
            Ok(()) => ExitCode::SUCCESS,
            Err(e) => {
                if e != "check-render failed" {
                    eprintln!("{e}");
                }
                ExitCode::from(1)
            }
        };
    }

    match run_corpus_with_paths(&codepoints_path, &small_path, &large_path, args.check) {
        Ok(lines) => {
            for line in lines {
                println!("{line}");
            }
            ExitCode::SUCCESS
        }
        Err(e) => {
            eprintln!("{e}");
            ExitCode::from(1)
        }
    }
}
