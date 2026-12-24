//! Shared multi-tier fuzzy scoring and optimal `O(m * n)` subsequence alignment for Stage's
//! Settings search box and Command Palette.

fn is_word_separator(ch: char) -> bool {
    matches!(
        ch,
        ' ' | '.' | '_' | '-' | '+' | '/' | ':' | '(' | ')' | ','
    )
}

fn is_boundary(chars: &[char], idx: usize) -> bool {
    idx == 0 || is_word_separator(chars[idx - 1])
}

/// Matching strictness for one candidate field in [`score_search_fields`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum MatchMode {
    /// Full structured fuzzy match (exact > prefix > word-boundary > substring > subsequence DP).
    Fuzzy,
    /// Contiguous match only (exact > prefix > word-boundary > substring); used for prose
    /// descriptions so unrelated queries cannot match scattered characters across a sentence.
    Substring,
    /// Prefix-only match for tokens of length >= 3; used for category tags (`colors`, `keybinds`,
    /// `geometry`, `behavior`) to prevent false-positive category dumps.
    CategoryPrefix,
}

/// Optimal `O(m * n)` fuzzy subsequence alignment with consecutive and word-boundary bonuses.
/// Returns `None` when `token` is not an ordered subsequence of `field`.
pub(crate) fn score_subsequence_dp(token: &[char], field: &[char]) -> Option<i32> {
    if token.is_empty() || token.len() > field.len() {
        return None;
    }
    const NEG_INF: i32 = i32::MIN / 4;
    let n = field.len();
    let mut prev = vec![NEG_INF; n];
    let mut matched_first = false;
    for j in 0..n {
        if field[j] == token[0] {
            let b = if is_boundary(field, j) { 18 } else { 0 };
            prev[j] = 12 + b - (j.min(16) as i32 / 2);
            matched_first = true;
        }
    }
    if !matched_first {
        return None;
    }

    let mut cur = vec![NEG_INF; n];
    for &tc in &token[1..] {
        cur.fill(NEG_INF);
        let mut best_gap = NEG_INF;
        let mut matched_any = false;
        for j in 0..n {
            if j > 0 {
                if best_gap > NEG_INF {
                    best_gap -= 1;
                }
                if j >= 2 && prev[j - 2] > NEG_INF {
                    best_gap = best_gap.max(prev[j - 2] - 1);
                }
            }
            if field[j] == tc {
                let consec = if j > 0 && prev[j - 1] > NEG_INF {
                    prev[j - 1] + 16
                } else {
                    NEG_INF
                };
                let base_prev = consec.max(best_gap);
                if base_prev > NEG_INF {
                    let b = if is_boundary(field, j) { 18 } else { 0 };
                    cur[j] = base_prev + 12 + b;
                    matched_any = true;
                }
            }
        }
        if !matched_any {
            return None;
        }
        std::mem::swap(&mut prev, &mut cur);
    }

    let best = prev.into_iter().max().unwrap_or(NEG_INF);
    (best > NEG_INF).then_some(best.clamp(1, 2_500))
}

/// Score a single lowercase query token against one lowercase candidate field using `mode`.
///
/// Strict tier hierarchy (invariant for any token length):
/// exact (`10_000`) > prefix (`8_000`) > word-boundary substring (`6_000`) >
/// arbitrary substring (`4_000`) > optimal fuzzy subsequence (`1..=2_500`).
pub(crate) fn score_token_with_mode(
    token: &[char],
    field: &[char],
    mode: MatchMode,
) -> Option<i32> {
    if token.is_empty() {
        return Some(0);
    }
    if token.len() > field.len() {
        return None;
    }
    if mode == MatchMode::CategoryPrefix {
        if token.len() < 3 {
            return None;
        }
        if token == field {
            return Some(10_000);
        }
        if field.starts_with(token) {
            let excess = (field.len() - token.len()).min(500) as i32;
            return Some(8_000 - excess);
        }
        return None;
    }
    if token == field {
        return Some(10_000);
    }
    if field.starts_with(token) {
        let excess = (field.len() - token.len()).min(500) as i32;
        return Some(8_000 - excess);
    }

    // Check contiguous substring match (preferring word-boundary occurrences).
    let mut best_substr: Option<i32> = None;
    for start in 0..=field.len() - token.len() {
        if &field[start..start + token.len()] == token {
            let penalty = start.min(500) as i32;
            let cand = if is_boundary(field, start) {
                6_000 - penalty
            } else {
                4_000 - penalty
            };
            best_substr = Some(best_substr.map_or(cand, |prev| prev.max(cand)));
            if is_boundary(field, start) {
                break;
            }
        }
    }
    if let Some(score) = best_substr {
        return Some(score);
    }
    if mode == MatchMode::Substring {
        return None;
    }

    score_subsequence_dp(token, field)
}

/// Multi-token case-insensitive fuzzy scorer across weighted candidate fields with per-field
/// [`MatchMode`]. Every whitespace-separated query token must match at least one field.
pub(crate) fn score_search_fields(query: &str, fields: &[(&str, i32, MatchMode)]) -> Option<i32> {
    let trimmed = query.trim();
    if trimmed.is_empty() {
        return Some(0);
    }
    let lowered_fields: Vec<(Vec<char>, i32, MatchMode)> = fields
        .iter()
        .filter(|(text, _, _)| !text.is_empty())
        .map(|(text, weight, mode)| (text.to_lowercase().chars().collect(), *weight, *mode))
        .collect();
    if lowered_fields.is_empty() {
        return None;
    }

    let tokens: Vec<Vec<char>> = trimmed
        .split_whitespace()
        .map(|tok| tok.to_lowercase().chars().collect())
        .collect();
    let mut total: i32 = 0;
    for tok in &tokens {
        let best_for_tok = lowered_fields
            .iter()
            .filter_map(|(fchars, weight, mode)| {
                score_token_with_mode(tok, fchars, *mode).map(|s| s + *weight)
            })
            .max()?;
        total = total.saturating_add(best_for_tok);
    }

    // Bonus when the full multi-word query also matches a single field contiguously/fuzzily.
    if tokens.len() > 1 {
        let full: Vec<char> = trimmed.to_lowercase().chars().collect();
        if let Some(full_bonus) = lowered_fields
            .iter()
            .filter_map(|(fchars, weight, mode)| {
                score_token_with_mode(&full, fchars, *mode).map(|s| (s + *weight) / 2)
            })
            .max()
        {
            total = total.saturating_add(full_bonus);
        }
    }

    Some(total)
}

/// True when `word` appears at a word boundary inside `haystack` (start of string or preceded by
/// a non-alphanumeric separator).
pub(crate) fn matches_word_boundary(haystack: &str, word: &str) -> bool {
    if word.is_empty() {
        return true;
    }
    let mut start = 0usize;
    while let Some(rel) = haystack[start..].find(word) {
        let pos = start + rel;
        let boundary = pos == 0
            || haystack[..pos]
                .chars()
                .next_back()
                .is_none_or(|c| !c.is_alphanumeric());
        if boundary {
            return true;
        }
        let step = haystack[pos..].chars().next().map_or(1, char::len_utf8);
        start = pos + step;
    }
    false
}

/// Multi-tier catalog scorer for the Command Palette:
/// exact (`5000`) > prefix (`4000`) > word-boundary (`3000`) > substring (`2000`) >
/// optimal DP fuzzy subsequence (`1100`) > category / metadata keyword match (`900`).
pub(crate) fn score_catalog_entry(
    query_lower: &str,
    words: &[String],
    label: &str,
    category_label: &str,
    extra_blob: Option<&str>,
) -> Option<i32> {
    if words.is_empty() {
        return Some(0);
    }
    let lbl = label.to_lowercase();
    let cat = category_label.to_lowercase();

    if lbl == query_lower {
        return Some(5000);
    }
    if lbl.starts_with(query_lower) {
        return Some(4000 - (lbl.len() as i32).min(200));
    }

    if words.iter().all(|w| matches_word_boundary(&lbl, w)) {
        return Some(3000 - (lbl.len() as i32).min(150));
    }

    if words.iter().all(|w| lbl.contains(w.as_str())) {
        let boundary_bonus = words
            .iter()
            .filter(|w| matches_word_boundary(&lbl, w))
            .count() as i32
            * 40;
        return Some(2000 + boundary_bonus - (lbl.len() as i32).min(150));
    }

    // Optimal DP fuzzy subsequence on label when every word matches via substring or >=2-char DP.
    let lbl_chars: Vec<char> = lbl.chars().collect();
    let mut fuzzy_sum = 0i32;
    let mut all_label_fuzzy = true;
    for w in words {
        if lbl.contains(w.as_str()) {
            fuzzy_sum += 120;
        } else {
            let w_chars: Vec<char> = w.chars().collect();
            if w_chars.len() >= 2 {
                if let Some(dp) = score_subsequence_dp(&w_chars, &lbl_chars) {
                    // Normalize DP score (`1..=2500`) gently with concise-label tiebreak.
                    fuzzy_sum += dp / 4 - (lbl_chars.len() as i32 / 3).min(40);
                    continue;
                }
            }
            all_label_fuzzy = false;
            break;
        }
    }
    if all_label_fuzzy {
        return Some(1100 + fuzzy_sum.clamp(-200, 500));
    }

    // Category + app metadata / keyword search (e.g. `"fleet"`, `"app fire"`, `"browser"`).
    let combined = match extra_blob {
        Some(blob) => format!("{lbl} {cat} {blob}"),
        None => format!("{lbl} {cat}"),
    };
    if words.iter().all(|w| combined.contains(w.as_str())) {
        let label_hits = words.iter().filter(|w| lbl.contains(w.as_str())).count() as i32;
        let cat_exact = i32::from(cat.starts_with(query_lower)) * 120;
        return Some(900 + label_hits * 60 + cat_exact - (lbl.len() as i32).min(120));
    }

    None
}

/// Multi-token case-insensitive fuzzy scorer across weighted candidate fields (all `Fuzzy`).
#[cfg(test)]
#[must_use]
pub(crate) fn fuzzy_match_score(query: &str, fields: &[(&str, i32)]) -> Option<i32> {
    let weighted: Vec<(&str, i32, MatchMode)> = fields
        .iter()
        .map(|&(text, weight)| (text, weight, MatchMode::Fuzzy))
        .collect();
    score_search_fields(query, &weighted)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn token_scoring_preserves_strict_tier_hierarchy() {
        let tok: Vec<char> = "dock".chars().collect();
        let exact =
            score_token_with_mode(&tok, &"dock".chars().collect::<Vec<_>>(), MatchMode::Fuzzy)
                .unwrap();
        let prefix = score_token_with_mode(
            &tok,
            &"dock_width".chars().collect::<Vec<_>>(),
            MatchMode::Fuzzy,
        )
        .unwrap();
        let boundary = score_token_with_mode(
            &tok,
            &"toggle dock".chars().collect::<Vec<_>>(),
            MatchMode::Fuzzy,
        )
        .unwrap();
        let substr = score_token_with_mode(
            &tok,
            &"undocked".chars().collect::<Vec<_>>(),
            MatchMode::Fuzzy,
        )
        .unwrap();
        let fuzzy = score_token_with_mode(
            &tok,
            &"dark outline click".chars().collect::<Vec<_>>(),
            MatchMode::Fuzzy,
        )
        .unwrap();
        assert!(exact > prefix && prefix > boundary && boundary > substr && substr > fuzzy);
    }

    #[test]
    fn optimal_dp_subsequence_prefers_word_boundary_over_early_greedy_hit() {
        // Query "td": contiguous word-boundary match in "xx_td" outscores scattered "t_xxxxx_d".
        let q: Vec<char> = "td".chars().collect();
        let scattered: Vec<char> = "t_xxxxx_d".chars().collect();
        let contiguous: Vec<char> = "xx_td".chars().collect();
        let s_scat = score_subsequence_dp(&q, &scattered).unwrap();
        let s_cont = score_subsequence_dp(&q, &contiguous).unwrap();
        assert!(
            s_cont > s_scat,
            "contiguous boundary ({s_cont}) should beat scattered ({s_scat})"
        );
    }

    #[test]
    fn substring_and_category_prefix_modes_reject_scattered_noise() {
        let fields = [
            ("Primary accent color", 0, MatchMode::Substring),
            ("colors", 0, MatchMode::CategoryPrefix),
        ];
        // Short category prefix (< 3 chars) never triggers CategoryPrefix.
        assert_eq!(
            score_search_fields("co", &[("colors", 0, MatchMode::CategoryPrefix)]),
            None
        );
        assert!(score_search_fields("col", &[("colors", 0, MatchMode::CategoryPrefix)]).is_some());
        // Substring mode rejects scattered characters across prose.
        assert_eq!(score_search_fields("pac", &fields), None);
        assert!(score_search_fields("accent", &fields).is_some());
    }

    /// Exhaustive reference scorer over every strictly-increasing match subsequence
    /// `0 <= i_0 < ... < i_{m-1} < n`, sharing no DP state or boundary helpers with production.
    fn brute_force_subsequence_score(token: &[char], field: &[char]) -> Option<i32> {
        fn boundary(field: &[char], idx: usize) -> i32 {
            let sep = idx > 0
                && matches!(
                    field[idx - 1],
                    ' ' | '.' | '_' | '-' | '+' | '/' | ':' | '(' | ')' | ','
                );
            i32::from(idx == 0 || sep) * 18
        }
        fn dfs(
            tok: &[char],
            fld: &[char],
            lo: usize,
            pos: &mut Vec<usize>,
            best: &mut Option<i32>,
        ) {
            if pos.len() == tok.len() {
                let mut s = 12 + boundary(fld, pos[0]) - (pos[0].min(16) as i32 / 2);
                for w in pos.windows(2) {
                    let gap = w[1] - w[0] - 1;
                    s += if gap == 0 { 16 } else { -(gap as i32) } + 12 + boundary(fld, w[1]);
                }
                *best = Some(best.map_or(s, |b| b.max(s)));
                return;
            }
            for i in lo..=fld.len() - (tok.len() - pos.len()) {
                if fld[i] == tok[pos.len()] {
                    pos.push(i);
                    dfs(tok, fld, i + 1, pos, best);
                    pos.pop();
                }
            }
        }
        if token.is_empty() || token.len() > field.len() {
            return None;
        }
        let (mut pos, mut best) = (Vec::with_capacity(token.len()), None);
        dfs(token, field, 0, &mut pos, &mut best);
        best.map(|s| s.clamp(1, 2_500))
    }

    /// Promise: `score_subsequence_dp` matches the exhaustive maximum-scoring alignment over all
    /// valid subsequences on short strings, returns `None` iff no subsequence exists, and never
    /// panics on mixed-case, delimiter, camelCase, repeated-char, or non-ASCII inputs.
    ///
    /// Method: 1,000-trial `glyph_verify::check` ShortLex-shrinking `Tape` PBT comparing
    /// `score_subsequence_dp` against `brute_force_subsequence_score` on queries (`0..=6` chars)
    /// and candidates (`0..=14` chars).
    #[test]
    fn score_subsequence_dp_matches_exhaustive_best_alignment_on_short_strings() {
        use glyph_verify::{check, Tape, TrialOptions};

        const POOL: &[char] = &[
            'a', 'b', 'a', 'b', 'a', 'A', 'B', 'A', ' ', '/', '-', '_', '.', '+', ':', '(', ')',
            ',', 'é', 'É', '日', '🦀',
        ];
        const DENSE: &[char] = &['a', 'b', 'A', '_', 'é'];
        let draw_char = |t: &mut Tape, dense: bool| {
            let k = t.pick(POOL.len() as u64) as usize;
            if dense {
                DENSE[k % DENSE.len()]
            } else {
                POOL[k]
            }
        };

        let (mut matched, mut missed) = (0u64, 0u64);
        let opts = TrialOptions {
            name: "fuzzy_dp_alignment".to_owned(),
            seed: 0xf022_a119,
            trials: 1_000,
            shrink_replays: 512,
            ..TrialOptions::default()
        };
        check(&opts, |tape| {
            let dense = tape.bool();
            let field = tape.vec(14, |t| draw_char(t, dense));
            let mode = tape.pick(3);
            let token: Vec<char> = if mode == 0 || field.is_empty() {
                tape.vec(6, |t| draw_char(t, dense))
            } else {
                let mut idxs = tape.vec(6, |t| t.pick(POOL.len() as u64) as usize % field.len());
                idxs.sort_unstable();
                if mode == 1 {
                    idxs.dedup();
                }
                idxs.into_iter().map(|i| field[i]).collect()
            };
            let (got, expected) = (
                score_subsequence_dp(&token, &field),
                brute_force_subsequence_score(&token, &field),
            );
            if got != expected {
                tape.show("token", token.iter().collect::<String>());
                tape.show("field", field.iter().collect::<String>());
                tape.show("got", format!("{got:?}"));
                tape.show("expected", format!("{expected:?}"));
                return false;
            }
            matched += u64::from(got.is_some());
            missed += u64::from(got.is_none());
            true
        })
        .assert_ok();
        assert!(
            matched > 0 && missed > 0,
            "matched={matched}, missed={missed}"
        );
    }
}
