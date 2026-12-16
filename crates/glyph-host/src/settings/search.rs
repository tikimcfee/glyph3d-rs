//! Fuzzy scoring for the Settings window's search box.

fn is_word_separator(ch: char) -> bool {
    matches!(
        ch,
        ' ' | '.' | '_' | '-' | '+' | '/' | ':' | '(' | ')' | ','
    )
}

fn is_boundary(chars: &[char], idx: usize) -> bool {
    idx == 0 || is_word_separator(chars[idx - 1])
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum MatchMode {
    /// Full structured fuzzy match (exact > prefix > word-boundary > substring > subsequence DP).
    Fuzzy,
    /// Contiguous match only (exact > prefix > word-boundary > substring); used for prose
    /// descriptions so unrelated queries cannot match scattered characters across a sentence.
    Substring,
    /// Prefix-only match for tokens of length >= 3; used for category tags (`colors`, `keybinds`,
    /// `geometry`, `behavior`) to prevent false-positive category dumps.
    CategoryPrefix,
}

/// Score a single lowercase query token against one lowercase candidate field using `mode`.
///
/// Strict tier hierarchy (invariant for any token length):
/// exact (`10_000`) > prefix (`8_000`) > word-boundary substring (`6_000`) >
/// arbitrary substring (`4_000`) > optimal fuzzy subsequence (`1..=2_500`).
fn score_token_with_mode(token: &[char], field: &[char], mode: MatchMode) -> Option<i32> {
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

    // Optimal O(m * n) fuzzy subsequence alignment with consecutive and word-boundary bonuses.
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
                // Advance the gapped-predecessor score by one skipped char (-1 penalty),
                // and allow starting a gap from `prev[j - 2]`.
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

pub(super) fn score_search_fields(query: &str, fields: &[(&str, i32, MatchMode)]) -> Option<i32> {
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

/// Multi-token case-insensitive fuzzy scorer across weighted candidate fields.
///
/// Every whitespace-separated query token must match at least one field; returns `Some(score)`
/// combining per-token best field scores (plus a whole-query match bonus when applicable) or
/// `None` if any token fails to match.
#[cfg(test)]
#[must_use]
pub(super) fn fuzzy_match_score(query: &str, fields: &[(&str, i32)]) -> Option<i32> {
    let weighted: Vec<(&str, i32, MatchMode)> = fields
        .iter()
        .map(|&(text, weight)| (text, weight, MatchMode::Fuzzy))
        .collect();
    score_search_fields(query, &weighted)
}
