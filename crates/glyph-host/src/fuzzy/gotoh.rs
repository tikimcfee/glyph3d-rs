//! Two-state Gotoh / Smith-Waterman optimal fuzzy subsequence alignment with affine gap
//! penalties, word-boundary / camelCase / path-separator / first-char / consecutive bonuses,
//! ASCII fast path, and full Unicode simple case folding.
//!
//! Adapted from `anomalyco/blood` (`pkg/fuzzy/fuzzy.blood`, MIT License).

/// Base score awarded for every matched byte/character.
pub const SCORE_MATCH: i32 = 16;
/// Bonus when a match starts at index 0 of the haystack.
pub const BONUS_FIRST: i32 = 16;
/// Bonus when a match immediately follows a path separator (`/` or `\`).
pub const BONUS_PATH: i32 = 10;
/// Bonus when a match lands on a camelCase transition (lowercase followed by uppercase).
pub const BONUS_CAMEL: i32 = 9;
/// Bonus when a match immediately follows a word delimiter (`_`, `-`, `.`, `:`, `' '`, `'\t'`,
/// `+`, `(`, `)`, `,`).
pub const BONUS_DELIM: i32 = 8;
/// Bonus for adjacent matched characters (outranks local boundary bonuses `12 > 10 > 9 > 8`).
pub const BONUS_CONSECUTIVE: i32 = 12;
/// Affine penalty for opening a new gap (first skipped character).
pub const PENALTY_GAP_START: i32 = 3;
/// Affine penalty for each additional skipped character in an open gap.
pub const PENALTY_GAP_EXT: i32 = 1;
/// Tie-breaking penalty when case-folding matches differing letter cases.
pub const PENALTY_CASE: i32 = 1;
/// Bonus awarded to anchored (`'exact`, `'boundary'`, `^prefix`, `suffix$`, `^whole$`) hits.
pub const ANCHOR_BONUS: i32 = 32;

/// Maximum needle length (bytes on ASCII path, Unicode scalars on UTF-8 path) scored by the
/// exact Gotoh DP; longer needles use the bounded two-start greedy fallback.
pub const MAX_DP_NEEDLE: usize = 256;

/// Maximum tight candidate window `[first, last]` scored by the exact Gotoh DP; wider windows
/// use the bounded two-start greedy fallback so scratch buffers never grow unboundedly.
pub const MAX_DP_HAYSTACK: usize = 4096;

/// Sentinel for unreachable DP cells. Adding the largest bonus or subtracting gap penalties
/// keeps unreachable cells well below [`REACH_CUT`] without overflowing `i32`.
pub(super) const UNREACHABLE: i32 = i32::MIN / 4;

/// Half of [`UNREACHABLE`]: any score strictly above this came from a real alignment.
pub(super) const REACH_CUT: i32 = UNREACHABLE / 2;

/// How a matcher compares letter case.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum CaseMode {
    /// Case-insensitive unless the needle contains any uppercase letter.
    Smart,
    /// Always case-sensitive.
    Sensitive,
    /// Always case-insensitive (ASCII fast path + Unicode simple case folding).
    #[default]
    Insensitive,
}

/// Concrete per-needle case-folding mode produced by [`resolve_case_fold`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CaseFold {
    /// Match bytes/scalars verbatim.
    Sensitive,
    /// Apply ASCII / Unicode simple case folding.
    Fold,
}

/// One accepted alignment from [`super::FuzzyScratch::match_indices`]: optimal Gotoh score plus
/// strictly increasing UTF-8 byte offsets of matched characters inside the haystack.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MatchResult {
    /// Optimal Gotoh / Smith-Waterman alignment score (or two-start greedy past DP caps).
    pub score: i32,
    /// Strictly increasing byte offsets of each matched character in the haystack.
    pub positions: Vec<usize>,
}

/// Precomputed previous-byte boundary bonus class for pure-ASCII fast paths:
/// - `BONUS_PATH` (`10`) after `/` or `\`
/// - `BONUS_DELIM` (`8`) after `_`, `-`, `.`, `:`, `' '`, `'\t'`, `+`, `(`, `)`, `,`
/// - `1` after `'a'..='z'` (awards `BONUS_CAMEL` = `9` when followed by `'A'..='Z'`)
/// - `0` otherwise.
const PREV_BON: [u8; 256] = {
    let mut table = [0u8; 256];
    table[b'/' as usize] = BONUS_PATH as u8;
    table[b'\\' as usize] = BONUS_PATH as u8;
    table[b'_' as usize] = BONUS_DELIM as u8;
    table[b'-' as usize] = BONUS_DELIM as u8;
    table[b'.' as usize] = BONUS_DELIM as u8;
    table[b':' as usize] = BONUS_DELIM as u8;
    table[b' ' as usize] = BONUS_DELIM as u8;
    table[b'\t' as usize] = BONUS_DELIM as u8;
    table[b'+' as usize] = BONUS_DELIM as u8;
    table[b'(' as usize] = BONUS_DELIM as u8;
    table[b')' as usize] = BONUS_DELIM as u8;
    table[b',' as usize] = BONUS_DELIM as u8;
    let mut b = b'a';
    while b <= b'z' {
        table[b as usize] = 1;
        b += 1;
    }
    table
};

/// Whether `ch` is a recognized word delimiter (used for substring boundary preference and
/// Gotoh word-boundary bonuses).
#[inline]
pub(super) fn is_word_separator(ch: char) -> bool {
    matches!(
        ch,
        ' ' | '\t' | '.' | '_' | '-' | '+' | '/' | '\\' | ':' | '(' | ')' | ','
    )
}

/// Simple Unicode case fold for one scalar (ASCII fast path + `ſ` -> `'s'`, `K` -> `'k'`, plus
/// standard Unicode simple lowercase mapping).
#[inline]
pub(super) fn fold_char(ch: char) -> char {
    if ch.is_ascii() {
        return ch.to_ascii_lowercase();
    }
    match ch {
        '\u{017F}' => 's', // Latin Small Letter Long S (`ſ`)
        '\u{212A}' => 'k', // Kelvin Sign (`K`)
        _ => ch.to_lowercase().next().unwrap_or(ch),
    }
}

/// Whether `s` holds any uppercase ASCII or Unicode scalar.
#[inline]
pub(super) fn has_uppercase(s: &str) -> bool {
    if s.is_ascii() {
        s.bytes().any(|b| b.is_ascii_uppercase())
    } else {
        s.chars().any(char::is_uppercase)
    }
}

/// Resolve `mode` for `needle` into a concrete [`CaseFold`] decision.
#[inline]
#[must_use]
pub fn resolve_case_fold(mode: CaseMode, needle: &str) -> CaseFold {
    match mode {
        CaseMode::Insensitive => CaseFold::Fold,
        CaseMode::Sensitive => CaseFold::Sensitive,
        CaseMode::Smart => {
            if has_uppercase(needle) {
                CaseFold::Sensitive
            } else {
                CaseFold::Fold
            }
        }
    }
}

#[inline]
fn ascii_eq(a: u8, b: u8, fold: bool) -> bool {
    if fold {
        a.eq_ignore_ascii_case(&b)
    } else {
        a == b
    }
}

/// Boundary bonus for ASCII byte `cur` immediately preceded by ASCII byte `prev`.
#[inline]
pub(super) fn boundary_after_ascii(prev: u8, cur: u8) -> u8 {
    let cls = PREV_BON[prev as usize];
    if cls != 1 {
        cls
    } else if cur.is_ascii_uppercase() {
        BONUS_CAMEL as u8
    } else {
        0
    }
}

/// Boundary bonus at byte index `idx` inside an ASCII haystack.
#[inline]
pub(super) fn boundary_bonus_ascii(hay: &[u8], idx: usize) -> u8 {
    if idx == 0 {
        BONUS_FIRST as u8
    } else {
        boundary_after_ascii(hay[idx - 1], hay[idx])
    }
}

/// Boundary bonus for decoded Unicode scalar `cur` immediately preceded by `prev`.
#[inline]
pub(super) fn boundary_after_char(prev: char, cur: char) -> u8 {
    if prev == '/' || prev == '\\' {
        BONUS_PATH as u8
    } else if prev.is_ascii() && PREV_BON[prev as usize] == BONUS_DELIM as u8 {
        BONUS_DELIM as u8
    } else if prev.is_lowercase() && cur.is_uppercase() {
        BONUS_CAMEL as u8
    } else {
        0
    }
}

/// Boundary bonus at UTF-8 byte offset `byte_pos` inside `hay`.
#[inline]
pub(super) fn boundary_bonus_str(hay: &str, byte_pos: usize) -> u8 {
    if byte_pos == 0 {
        return BONUS_FIRST as u8;
    }
    if hay.is_ascii() {
        return boundary_after_ascii(hay.as_bytes()[byte_pos - 1], hay.as_bytes()[byte_pos]);
    }
    let Some(prev) = hay[..byte_pos].chars().next_back() else {
        return BONUS_FIRST as u8;
    };
    let Some(cur) = hay[byte_pos..].chars().next() else {
        return 0;
    };
    boundary_after_char(prev, cur)
}

/// Reusable DP and Unicode decode buffers owned by [`super::FuzzyScratch`].
#[derive(Clone, Debug, Default)]
pub(super) struct DpBufs {
    /// Previous DP `M` (match) row.
    row_a: Vec<i32>,
    /// Current DP `M` (match) row.
    row_b: Vec<i32>,
    /// Precomputed per-column boundary bonus in the tight candidate window.
    bonus: Vec<u8>,
    /// Parent backtrack table (`m * w`), grown only when caller asks for match positions.
    parents: Vec<u16>,
    /// Reusable Unicode needle scalars (raw and case-folded).
    needle_raw: Vec<char>,
    needle_fold: Vec<char>,
    /// Reusable Unicode tight-window haystack scalars (raw, folded, and byte offsets).
    hay_raw: Vec<char>,
    hay_fold: Vec<char>,
    hay_offsets: Vec<usize>,
}

impl DpBufs {
    pub(super) fn with_capacity(window_cap: usize) -> Self {
        let cap = window_cap.clamp(64, MAX_DP_HAYSTACK);
        Self {
            row_a: vec![0; cap],
            row_b: vec![0; cap],
            bonus: vec![0; cap],
            parents: Vec::new(),
            needle_raw: Vec::with_capacity(64),
            needle_fold: Vec::with_capacity(64),
            hay_raw: Vec::with_capacity(cap),
            hay_fold: Vec::with_capacity(cap),
            hay_offsets: Vec::with_capacity(cap),
        }
    }

    #[inline]
    fn ensure_rows(&mut self, w: usize) {
        if self.row_a.len() < w {
            let cap = w.max(64).next_power_of_two().min(MAX_DP_HAYSTACK);
            self.row_a.resize(cap, 0);
            self.row_b.resize(cap, 0);
            self.bonus.resize(cap, 0);
        }
    }

    #[inline]
    fn ensure_parents(&mut self, w: usize, m: usize) {
        self.ensure_rows(w);
        let need = m * w;
        if self.parents.len() < need {
            let max_cap = MAX_DP_NEEDLE * MAX_DP_HAYSTACK;
            let cap = need.next_power_of_two().min(max_cap).max(need);
            self.parents.resize(cap, 0);
        }
    }

    /// Optimal two-state Gotoh / Smith-Waterman alignment score of `needle` in `hay`.
    ///
    /// When `out_positions` is `Some`, clears and fills it with strictly increasing UTF-8 byte
    /// offsets of each matched character on `Some(score)` (untouched on `None`).
    pub(super) fn score(
        &mut self,
        needle: &str,
        hay: &str,
        fold: CaseFold,
        out_positions: Option<&mut Vec<usize>>,
    ) -> Option<i32> {
        if needle.is_empty() {
            if let Some(out) = out_positions {
                out.clear();
            }
            return Some(0);
        }
        if hay.is_empty() {
            return None;
        }
        let folding = fold == CaseFold::Fold;
        if needle.is_ascii() && hay.is_ascii() {
            self.score_ascii(needle.as_bytes(), hay.as_bytes(), folding, out_positions)
        } else {
            self.score_unicode(needle, hay, folding, out_positions)
        }
    }

    /// Pure-ASCII fast path: operates directly on `&[u8]` with zero UTF-8 decoding.
    fn score_ascii(
        &mut self,
        needle: &[u8],
        hay: &[u8],
        fold: bool,
        out_positions: Option<&mut Vec<usize>>,
    ) -> Option<i32> {
        let m = needle.len();
        let h = hay.len();
        if m > h {
            return None;
        }

        // 1. Forward scan prefilter: locate earliest `first` (pos[0]) and `hi` (1 + earliest pos[m-1]).
        let n0 = needle[0];
        let mut first = None;
        for (j, &b) in hay.iter().enumerate().take(h - m + 1) {
            if ascii_eq(n0, b, fold) {
                first = Some(j);
                break;
            }
        }
        let first = first?;

        // Single-byte fast path: no backward scan, no DP rows, sound early exit at `SCORE_MATCH + BONUS_PATH`.
        if m == 1 {
            let (score, pos) = score_single_ascii(hay, n0, fold, first);
            if let Some(out) = out_positions {
                out.clear();
                out.push(pos);
            }
            return Some(score);
        }

        let mut at = first + 1;
        for (k, &nb) in needle.iter().enumerate().skip(1) {
            let lim = h - m + 1 + k;
            let mut found = None;
            for (j, &hb) in hay.iter().enumerate().take(lim).skip(at) {
                if ascii_eq(nb, hb, fold) {
                    found = Some(j);
                    break;
                }
            }
            at = found? + 1;
        }
        let hi = at;

        // 2. Backward scan: tighten `[first, last]` and find latest valid `pos[0]` (`lo`).
        let mut left = m;
        let mut last = 0usize;
        let mut lo = first;
        let mut back = h;
        while back > first {
            back -= 1;
            if ascii_eq(needle[left - 1], hay[back], fold) {
                if left == m {
                    last = back;
                }
                left -= 1;
                if left == 0 {
                    lo = back;
                    break;
                }
            }
        }

        let w = last - first + 1;
        // 3. Contiguous shortcut: only one embedding exists in `[first..=last]`.
        if w == m {
            let score = contiguous_score_ascii(needle, hay, first, fold);
            if let Some(out) = out_positions {
                out.clear();
                out.extend(first..first + m);
            }
            return Some(score);
        }

        // 4. Bounded two-start greedy fallback past DP caps.
        if m > MAX_DP_NEEDLE || w > MAX_DP_HAYSTACK {
            return greedy_ascii(needle, hay, fold, first, lo, out_positions);
        }

        // 5. Exact two-state Gotoh DP (`M` match row + `D` affine-gap state) over tight window.
        let want_pos = out_positions.is_some();
        if want_pos {
            self.ensure_parents(w, m);
        } else {
            self.ensure_rows(w);
        }

        let hw = &hay[first..=last];
        let bon = &mut self.bonus[..w];
        bon[0] = boundary_bonus_ascii(hay, first);
        for c in 1..w {
            bon[c] = boundary_after_ascii(hw[c - 1], hw[c]);
        }

        let lo_rel = lo - first;
        let row_a = &mut self.row_a[..w];
        for c in 0..=lo_rel {
            let hc = hw[c];
            if ascii_eq(n0, hc, fold) {
                let cpen = if fold && hc != n0 { PENALTY_CASE } else { 0 };
                row_a[c] = SCORE_MATCH + i32::from(bon[c]) - cpen;
            } else {
                row_a[c] = UNREACHABLE;
            }
        }
        for cell in &mut row_a[(lo_rel + 1)..w] {
            *cell = UNREACHABLE;
        }

        for (i, &nb) in needle.iter().enumerate().skip(1) {
            let last_rel = w - (m - i);
            let (prev, cur) = if i & 1 == 1 {
                (&self.row_a[..w], &mut self.row_b[..w])
            } else {
                (&self.row_b[..w], &mut self.row_a[..w])
            };
            let bon = &self.bonus[..w];
            let par_row = if want_pos {
                Some(&mut self.parents[i * w..(i + 1) * w])
            } else {
                None
            };

            gotoh_row_ascii(prev, cur, bon, hw, i, last_rel, nb, fold, par_row);
        }

        let fin = if (m - 1) & 1 == 0 {
            &self.row_a[..w]
        } else {
            &self.row_b[..w]
        };
        let min_end = hi - 1 - first;
        let mut best_score = UNREACHABLE;
        let mut best_end = min_end;
        for (c, &s) in fin.iter().enumerate().skip(min_end) {
            if s > best_score {
                best_score = s;
                best_end = c;
            }
        }
        if best_score <= REACH_CUT {
            return None;
        }

        if let Some(out) = out_positions {
            out.clear();
            let mut here = best_end;
            let mut i = m - 1;
            loop {
                out.push(first + here);
                if i == 0 {
                    break;
                }
                here = usize::from(self.parents[i * w + here]);
                i -= 1;
            }
            out.reverse();
        }
        Some(best_score)
    }

    /// Full UTF-8 scalar two-state Gotoh DP using reused decode buffers (zero alloc when warm).
    fn score_unicode(
        &mut self,
        needle: &str,
        hay: &str,
        fold: bool,
        out_positions: Option<&mut Vec<usize>>,
    ) -> Option<i32> {
        // Streaming forward prefilter before populating `hay_raw`: zero DP scratch touched on miss.
        let mut n_iter = needle.chars();
        let mut cur_n = n_iter.next()?;
        let mut want = if fold { fold_char(cur_n) } else { cur_n };
        let mut first_byte = None;
        let mut last_char_want = want;
        for ch in needle.chars() {
            last_char_want = if fold { fold_char(ch) } else { ch };
        }

        let mut matched_all = false;
        let mut hi_unit = 0usize;
        let mut last_end_byte = 0usize;
        let mut w_units = 0usize;
        let mut seen_after_first = 0usize;

        for (byte_idx, hch) in hay.char_indices() {
            let hc = if fold { fold_char(hch) } else { hch };
            if first_byte.is_none() {
                if hc != want {
                    continue;
                }
                first_byte = Some(byte_idx);
            }
            seen_after_first += 1;
            if !matched_all && hc == want {
                if let Some(next_n) = n_iter.next() {
                    cur_n = next_n;
                    want = if fold { fold_char(cur_n) } else { cur_n };
                } else {
                    matched_all = true;
                    hi_unit = seen_after_first;
                }
            }
            if hc == last_char_want {
                last_end_byte = byte_idx + hch.len_utf8();
                w_units = seen_after_first;
            }
        }
        if !matched_all {
            return None;
        }
        let first_byte = first_byte?;

        // Decode needle into reusable scratch.
        self.needle_raw.clear();
        self.needle_fold.clear();
        for ch in needle.chars() {
            self.needle_raw.push(ch);
            self.needle_fold.push(if fold { fold_char(ch) } else { ch });
        }
        let m = self.needle_raw.len();

        // Single-scalar Unicode fast path.
        if m == 1 {
            let nr0 = self.needle_raw[0];
            let nf0 = self.needle_fold[0];
            let mut best_score = UNREACHABLE;
            let mut best_byte = first_byte;
            let mut prev_ch = if first_byte > 0 {
                hay[..first_byte].chars().next_back()
            } else {
                None
            };
            for (rel, hch) in hay[first_byte..].char_indices() {
                let hc = if fold { fold_char(hch) } else { hch };
                if hc == nf0 {
                    let bon = match prev_ch {
                        None => BONUS_FIRST,
                        Some(p) => i32::from(boundary_after_char(p, hch)),
                    };
                    let cpen = if fold && hch != nr0 { PENALTY_CASE } else { 0 };
                    let s = SCORE_MATCH + bon - cpen;
                    if s > best_score {
                        best_score = s;
                        best_byte = first_byte + rel;
                        if best_score >= SCORE_MATCH + BONUS_PATH {
                            break;
                        }
                    }
                }
                prev_ch = Some(hch);
            }
            if best_score <= REACH_CUT {
                return None;
            }
            if let Some(out) = out_positions {
                out.clear();
                out.push(best_byte);
            }
            return Some(best_score);
        }

        // Bounded two-start greedy fallback past DP caps.
        if m > MAX_DP_NEEDLE || w_units > MAX_DP_HAYSTACK {
            return greedy_unicode(
                &self.needle_raw,
                &self.needle_fold,
                hay,
                fold,
                first_byte,
                last_end_byte,
                out_positions,
            );
        }

        // Populate tight-window haystack scratch (`w_units <= MAX_DP_HAYSTACK`).
        self.hay_raw.clear();
        self.hay_fold.clear();
        self.hay_offsets.clear();
        for (rel, hch) in hay[first_byte..last_end_byte].char_indices() {
            self.hay_raw.push(hch);
            self.hay_fold.push(if fold { fold_char(hch) } else { hch });
            self.hay_offsets.push(first_byte + rel);
        }
        let w = self.hay_raw.len();
        debug_assert_eq!(w, w_units);

        // Backward scan inside the decoded window to find latest valid `pos[0]` (`lo_rel`).
        let mut left = m;
        let mut back = w;
        while back > 0 {
            back -= 1;
            if self.hay_fold[back] == self.needle_fold[left - 1] {
                left -= 1;
                if left == 0 {
                    break;
                }
            }
        }
        let lo_rel = back;

        // Contiguous shortcut when `w == m`.
        if w == m {
            let bon0 = i32::from(boundary_bonus_str(hay, first_byte));
            let mut total = SCORE_MATCH * (m as i32) + BONUS_CONSECUTIVE * ((m - 1) as i32) + bon0;
            if fold {
                for c in 0..m {
                    if self.hay_raw[c] != self.needle_raw[c] {
                        total -= PENALTY_CASE;
                    }
                }
            }
            if let Some(out) = out_positions {
                out.clear();
                out.extend_from_slice(&self.hay_offsets[..m]);
            }
            return Some(total);
        }

        let want_pos = out_positions.is_some();
        if want_pos {
            self.ensure_parents(w, m);
        } else {
            self.ensure_rows(w);
        }

        let bon = &mut self.bonus[..w];
        bon[0] = boundary_bonus_str(hay, first_byte);
        for c in 1..w {
            bon[c] = boundary_after_char(self.hay_raw[c - 1], self.hay_raw[c]);
        }

        let nr0 = self.needle_raw[0];
        let nf0 = self.needle_fold[0];
        let row_a = &mut self.row_a[..w];
        for c in 0..=lo_rel {
            if self.hay_fold[c] == nf0 {
                let cpen = if fold && self.hay_raw[c] != nr0 {
                    PENALTY_CASE
                } else {
                    0
                };
                row_a[c] = SCORE_MATCH + i32::from(bon[c]) - cpen;
            } else {
                row_a[c] = UNREACHABLE;
            }
        }
        for cell in &mut row_a[(lo_rel + 1)..w] {
            *cell = UNREACHABLE;
        }

        for i in 1..m {
            let last_rel = w - (m - i);
            let nri = self.needle_raw[i];
            let nfi = self.needle_fold[i];
            let (prev, cur) = if i & 1 == 1 {
                (&self.row_a[..w], &mut self.row_b[..w])
            } else {
                (&self.row_b[..w], &mut self.row_a[..w])
            };
            let bon = &self.bonus[..w];
            let hr = &self.hay_raw[..w];
            let hf = &self.hay_fold[..w];
            let par_row = if want_pos {
                Some(&mut self.parents[i * w..(i + 1) * w])
            } else {
                None
            };

            gotoh_row_unicode(prev, cur, bon, hr, hf, i, last_rel, nri, nfi, fold, par_row);
        }

        let fin = if (m - 1) & 1 == 0 {
            &self.row_a[..w]
        } else {
            &self.row_b[..w]
        };
        let min_end = hi_unit - 1;
        let mut best_score = UNREACHABLE;
        let mut best_end = min_end;
        for (c, &s) in fin.iter().enumerate().skip(min_end) {
            if s > best_score {
                best_score = s;
                best_end = c;
            }
        }
        if best_score <= REACH_CUT {
            return None;
        }

        if let Some(out) = out_positions {
            out.clear();
            let mut here = best_end;
            let mut i = m - 1;
            loop {
                out.push(self.hay_offsets[here]);
                if i == 0 {
                    break;
                }
                here = usize::from(self.parents[i * w + here]);
                i -= 1;
            }
            out.reverse();
        }
        Some(best_score)
    }
}

/// Fast zero-allocation subsequence membership check without computing scores.
pub(super) fn is_subsequence(needle: &str, hay: &str, fold: CaseFold) -> bool {
    if needle.is_empty() {
        return true;
    }
    if hay.is_empty() {
        return false;
    }
    let folding = fold == CaseFold::Fold;
    if needle.is_ascii() && hay.is_ascii() {
        let nb = needle.as_bytes();
        let hb = hay.as_bytes();
        if nb.len() > hb.len() {
            return false;
        }
        let mut ni = 0usize;
        for &b in hb {
            if ascii_eq(nb[ni], b, folding) {
                ni += 1;
                if ni == nb.len() {
                    return true;
                }
            }
        }
        return false;
    }

    let mut n_iter = needle.chars();
    let Some(first_n) = n_iter.next() else {
        return true;
    };
    let mut want = if folding { fold_char(first_n) } else { first_n };
    for hch in hay.chars() {
        let hc = if folding { fold_char(hch) } else { hch };
        if hc == want {
            match n_iter.next() {
                Some(next_n) => want = if folding { fold_char(next_n) } else { next_n },
                None => return true,
            }
        }
    }
    false
}

/// Single-row two-state Gotoh recurrence (`M` match / `D` affine-gap) on ASCII bytes.
#[inline]
#[expect(
    clippy::too_many_arguments,
    reason = "hot inner DP row kernel kept flat in registers with split slice borrows"
)]
fn gotoh_row_ascii(
    prev: &[i32],
    cur: &mut [i32],
    bon: &[u8],
    hw: &[u8],
    i: usize,
    last_rel: usize,
    raw_nb: u8,
    fold: bool,
    mut par_row: Option<&mut [u16]>,
) {
    // Column `c == i`: only consecutive diagonal from `prev[i - 1]` is reachable.
    let hi_b = hw[i];
    if ascii_eq(raw_nb, hi_b, fold) && prev[i - 1] > REACH_CUT {
        let cpen = if fold && hi_b != raw_nb {
            PENALTY_CASE
        } else {
            0
        };
        cur[i] = prev[i - 1] + BONUS_CONSECUTIVE + SCORE_MATCH - cpen;
        if let Some(par) = par_row.as_deref_mut() {
            par[i] = (i - 1) as u16;
        }
    } else {
        cur[i] = UNREACHABLE;
    }

    // State `D`: best score after opening/extending an affine gap ending at `c - 1`.
    let mut d_gap = UNREACHABLE;
    let mut d_parent: u16 = 0;

    for c in (i + 1)..=last_rel {
        let k = c - 2;
        let pk = prev[k];
        let open = if pk > REACH_CUT {
            pk - PENALTY_GAP_START
        } else {
            UNREACHABLE
        };
        let extend = if d_gap > REACH_CUT {
            d_gap - PENALTY_GAP_EXT
        } else {
            UNREACHABLE
        };
        if open > REACH_CUT && open >= extend {
            d_gap = open;
            d_parent = k as u16;
        } else if extend > REACH_CUT {
            d_gap = extend;
        } else {
            d_gap = UNREACHABLE;
        }

        let hc = hw[c];
        if !ascii_eq(raw_nb, hc, fold) {
            cur[c] = UNREACHABLE;
            continue;
        }

        let pd = prev[c - 1];
        let diag = if pd > REACH_CUT {
            pd + BONUS_CONSECUTIVE
        } else {
            UNREACHABLE
        };
        let gap = if d_gap > REACH_CUT {
            d_gap + i32::from(bon[c])
        } else {
            UNREACHABLE
        };
        let (best, from) = if gap > diag {
            (gap, d_parent)
        } else {
            (diag, (c - 1) as u16)
        };
        if best > REACH_CUT {
            let cpen = if fold && hc != raw_nb {
                PENALTY_CASE
            } else {
                0
            };
            cur[c] = best + SCORE_MATCH - cpen;
            if let Some(par) = par_row.as_deref_mut() {
                par[c] = from;
            }
        } else {
            cur[c] = UNREACHABLE;
        }
    }
}

/// Single-row two-state Gotoh recurrence (`M` match / `D` affine-gap) on decoded Unicode scalars.
#[inline]
#[expect(
    clippy::too_many_arguments,
    reason = "hot inner DP row kernel kept flat in registers with split slice borrows"
)]
fn gotoh_row_unicode(
    prev: &[i32],
    cur: &mut [i32],
    bon: &[u8],
    hr: &[char],
    hf: &[char],
    i: usize,
    last_rel: usize,
    raw_n: char,
    fold_n: char,
    fold: bool,
    mut par_row: Option<&mut [u16]>,
) {
    if hf[i] == fold_n && prev[i - 1] > REACH_CUT {
        let cpen = if fold && hr[i] != raw_n {
            PENALTY_CASE
        } else {
            0
        };
        cur[i] = prev[i - 1] + BONUS_CONSECUTIVE + SCORE_MATCH - cpen;
        if let Some(par) = par_row.as_deref_mut() {
            par[i] = (i - 1) as u16;
        }
    } else {
        cur[i] = UNREACHABLE;
    }

    let mut d_gap = UNREACHABLE;
    let mut d_parent: u16 = 0;

    for c in (i + 1)..=last_rel {
        let k = c - 2;
        let pk = prev[k];
        let open = if pk > REACH_CUT {
            pk - PENALTY_GAP_START
        } else {
            UNREACHABLE
        };
        let extend = if d_gap > REACH_CUT {
            d_gap - PENALTY_GAP_EXT
        } else {
            UNREACHABLE
        };
        if open > REACH_CUT && open >= extend {
            d_gap = open;
            d_parent = k as u16;
        } else if extend > REACH_CUT {
            d_gap = extend;
        } else {
            d_gap = UNREACHABLE;
        }

        if hf[c] != fold_n {
            cur[c] = UNREACHABLE;
            continue;
        }

        let pd = prev[c - 1];
        let diag = if pd > REACH_CUT {
            pd + BONUS_CONSECUTIVE
        } else {
            UNREACHABLE
        };
        let gap = if d_gap > REACH_CUT {
            d_gap + i32::from(bon[c])
        } else {
            UNREACHABLE
        };
        let (best, from) = if gap > diag {
            (gap, d_parent)
        } else {
            (diag, (c - 1) as u16)
        };
        if best > REACH_CUT {
            let cpen = if fold && hr[c] != raw_n {
                PENALTY_CASE
            } else {
                0
            };
            cur[c] = best + SCORE_MATCH - cpen;
            if let Some(par) = par_row.as_deref_mut() {
                par[c] = from;
            }
        } else {
            cur[c] = UNREACHABLE;
        }
    }
}

#[inline]
fn score_single_ascii(hay: &[u8], target: u8, fold: bool, first: usize) -> (i32, usize) {
    let cpen0 = if fold && hay[first] != target {
        PENALTY_CASE
    } else {
        0
    };
    let mut best_s = SCORE_MATCH + i32::from(boundary_bonus_ascii(hay, first)) - cpen0;
    let mut best_p = first;
    if best_s >= SCORE_MATCH + BONUS_PATH {
        return (best_s, best_p);
    }
    for (j, &b) in hay.iter().enumerate().skip(first + 1) {
        if ascii_eq(target, b, fold) {
            let cpen = if fold && b != target { PENALTY_CASE } else { 0 };
            let s = SCORE_MATCH + i32::from(boundary_after_ascii(hay[j - 1], b)) - cpen;
            if s > best_s {
                best_s = s;
                best_p = j;
                if best_s >= SCORE_MATCH + BONUS_PATH {
                    break;
                }
            }
        }
    }
    (best_s, best_p)
}

#[inline]
fn contiguous_score_ascii(needle: &[u8], hay: &[u8], base: usize, fold: bool) -> i32 {
    let m = needle.len() as i32;
    let mut total =
        SCORE_MATCH * m + BONUS_CONSECUTIVE * (m - 1) + i32::from(boundary_bonus_ascii(hay, base));
    if fold {
        for (c, &nb) in needle.iter().enumerate() {
            if hay[base + c] != nb {
                total -= PENALTY_CASE;
            }
        }
    }
    total
}

fn greedy_from_ascii(
    needle: &[u8],
    hay: &[u8],
    fold: bool,
    start: usize,
    mut out_positions: Option<&mut Vec<usize>>,
) -> Option<i32> {
    if let Some(out) = out_positions.as_deref_mut() {
        out.clear();
    }
    let m = needle.len();
    let mut score = 0i32;
    let mut taken = 0usize;
    let mut prev = 0usize;
    for (j, &hb) in hay.iter().enumerate().skip(start) {
        if taken >= m {
            break;
        }
        let nb = needle[taken];
        if ascii_eq(nb, hb, fold) {
            let cpen = if fold && hb != nb { PENALTY_CASE } else { 0 };
            score = score.saturating_add(SCORE_MATCH - cpen);
            if taken == 0 {
                score = score.saturating_add(i32::from(boundary_bonus_ascii(hay, j)));
            } else {
                let gap = j - prev - 1;
                if gap == 0 {
                    score = score.saturating_add(BONUS_CONSECUTIVE);
                } else {
                    let gap_pen = PENALTY_GAP_START
                        .saturating_add(PENALTY_GAP_EXT.saturating_mul((gap - 1) as i32));
                    score = score
                        .saturating_add(i32::from(boundary_after_ascii(hay[j - 1], hb)))
                        .saturating_sub(gap_pen);
                }
            }
            prev = j;
            taken += 1;
            if let Some(out) = out_positions.as_deref_mut() {
                out.push(j);
            }
        }
    }
    (taken == m).then_some(score)
}

fn greedy_ascii(
    needle: &[u8],
    hay: &[u8],
    fold: bool,
    first: usize,
    lo: usize,
    out_positions: Option<&mut Vec<usize>>,
) -> Option<i32> {
    let sf = greedy_from_ascii(needle, hay, fold, first, None)?;
    if lo > first {
        if let Some(sl) = greedy_from_ascii(needle, hay, fold, lo, None) {
            if sl > sf {
                return if out_positions.is_some() {
                    greedy_from_ascii(needle, hay, fold, lo, out_positions)
                } else {
                    Some(sl)
                };
            }
        }
    }
    if out_positions.is_some() {
        greedy_from_ascii(needle, hay, fold, first, out_positions)
    } else {
        Some(sf)
    }
}

fn greedy_from_unicode(
    needle_raw: &[char],
    needle_fold: &[char],
    hay: &str,
    fold: bool,
    start_byte: usize,
    end_byte: usize,
    mut out_positions: Option<&mut Vec<usize>>,
) -> Option<i32> {
    if let Some(out) = out_positions.as_deref_mut() {
        out.clear();
    }
    let m = needle_raw.len();
    let mut score = 0i32;
    let mut taken = 0usize;
    let mut prev_unit = 0usize;
    let mut prev_ch = if start_byte > 0 {
        hay[..start_byte].chars().next_back()
    } else {
        None
    };

    for (unit_idx, (rel, hch)) in hay[start_byte..end_byte].char_indices().enumerate() {
        if taken >= m {
            break;
        }
        let hc = if fold { fold_char(hch) } else { hch };
        if hc == needle_fold[taken] {
            let cpen = if fold && hch != needle_raw[taken] {
                PENALTY_CASE
            } else {
                0
            };
            score = score.saturating_add(SCORE_MATCH - cpen);
            let bon = match prev_ch {
                None => BONUS_FIRST,
                Some(p) => i32::from(boundary_after_char(p, hch)),
            };
            if taken == 0 {
                score = score.saturating_add(bon);
            } else {
                let gap = unit_idx - prev_unit - 1;
                if gap == 0 {
                    score = score.saturating_add(BONUS_CONSECUTIVE);
                } else {
                    let gap_pen = PENALTY_GAP_START
                        .saturating_add(PENALTY_GAP_EXT.saturating_mul((gap - 1) as i32));
                    score = score.saturating_add(bon).saturating_sub(gap_pen);
                }
            }
            prev_unit = unit_idx;
            taken += 1;
            if let Some(out) = out_positions.as_deref_mut() {
                out.push(start_byte + rel);
            }
        }
        prev_ch = Some(hch);
    }
    (taken == m).then_some(score)
}

fn greedy_unicode(
    needle_raw: &[char],
    needle_fold: &[char],
    hay: &str,
    fold: bool,
    first_byte: usize,
    last_end_byte: usize,
    out_positions: Option<&mut Vec<usize>>,
) -> Option<i32> {
    // Backward scan for latest valid `pos[0]` (`lo_byte`).
    let m = needle_fold.len();
    let mut left = m;
    let mut lo_byte = first_byte;
    for (rel, hch) in hay[first_byte..last_end_byte].char_indices().rev() {
        let hc = if fold { fold_char(hch) } else { hch };
        if hc == needle_fold[left - 1] {
            left -= 1;
            if left == 0 {
                lo_byte = first_byte + rel;
                break;
            }
        }
    }

    let sf = greedy_from_unicode(
        needle_raw,
        needle_fold,
        hay,
        fold,
        first_byte,
        last_end_byte,
        None,
    )?;
    if lo_byte > first_byte {
        if let Some(sl) = greedy_from_unicode(
            needle_raw,
            needle_fold,
            hay,
            fold,
            lo_byte,
            last_end_byte,
            None,
        ) {
            if sl > sf {
                return if out_positions.is_some() {
                    greedy_from_unicode(
                        needle_raw,
                        needle_fold,
                        hay,
                        fold,
                        lo_byte,
                        last_end_byte,
                        out_positions,
                    )
                } else {
                    Some(sl)
                };
            }
        }
    }
    if out_positions.is_some() {
        greedy_from_unicode(
            needle_raw,
            needle_fold,
            hay,
            fold,
            first_byte,
            last_end_byte,
            out_positions,
        )
    } else {
        Some(sf)
    }
}
