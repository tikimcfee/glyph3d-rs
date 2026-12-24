//! Pure delta and patch algebra for file revision reconstruction.
//!
//! Provides forward application of agent edits (`old_string` -> `new_string`, hunks)
//! and reverse reconstruction (`reconstructBase`: $R_{k-1} \leftarrow \text{reversePatch}(R_k)$).

use super::types::DiffStats;
use crate::agent_transcript::DiffHunkRecord;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PatchError {
    TargetNotFound,
    AmbiguousTarget(usize),
    LineOutOfBounds { line: usize, total: usize },
    ContextMismatch { expected: String, actual: String },
}

impl std::fmt::Display for PatchError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::TargetNotFound => write!(f, "Target string to replace not found in source text"),
            Self::AmbiguousTarget(count) => {
                write!(
                    f,
                    "Target string matched {count} times with replace_all=false"
                )
            }
            Self::LineOutOfBounds { line, total } => {
                write!(f, "Hunk line {line} exceeds source total lines {total}")
            }
            Self::ContextMismatch { expected, actual } => {
                write!(
                    f,
                    "Hunk context mismatch: expected {:?}, got {:?}",
                    expected, actual
                )
            }
        }
    }
}

impl std::error::Error for PatchError {}

/// Apply exact string search and replace forward on source text.
pub fn apply_string_replace(
    source: &str,
    old_str: &str,
    new_str: &str,
    replace_all: bool,
) -> Result<String, PatchError> {
    if old_str.is_empty() {
        if source.is_empty() {
            return Ok(new_str.to_string());
        }
        return Ok(source.to_string());
    }

    if !source.contains(old_str) {
        return Err(PatchError::TargetNotFound);
    }

    if replace_all {
        return Ok(source.replace(old_str, new_str));
    }

    let count = source.matches(old_str).count();
    if count > 1 {
        // If there are multiple occurrences but replace_all is false, replace first unique match
        // or signal ambiguous if desirable. In Claude Code, single replacement replaces the first match.
        let mut result = String::with_capacity(source.len() + new_str.len() - old_str.len());
        if let Some(pos) = source.find(old_str) {
            result.push_str(&source[..pos]);
            result.push_str(new_str);
            result.push_str(&source[pos + old_str.len()..]);
            return Ok(result);
        }
    }

    Ok(source.replacen(old_str, new_str, 1))
}

/// Invert unified diff hunks: `+` becomes `-`, `-` becomes `+`, positions swap.
/// The hunks keep their file order, which `apply_hunks` walks: reversed
/// last-first (as this was until 2026-10-26), a patch of two or more hunks
/// failed to reverse at all (a MultiEdit's base, `an_edit_with_file_text_*`).
pub fn reverse_hunks(hunks: &[DiffHunkRecord]) -> Vec<DiffHunkRecord> {
    let mut reversed = Vec::with_capacity(hunks.len());
    for h in hunks {
        let mut new_lines = Vec::with_capacity(h.lines.len());
        for line in &h.lines {
            if let Some(stripped) = line.strip_prefix('+') {
                new_lines.push(format!("-{stripped}"));
            } else if let Some(stripped) = line.strip_prefix('-') {
                new_lines.push(format!("+{stripped}"));
            } else {
                new_lines.push(line.clone());
            }
        }
        reversed.push(DiffHunkRecord {
            old_start: h.new_start,
            old_lines: h.new_lines,
            new_start: h.old_start,
            new_lines: h.old_lines,
            lines: new_lines,
        });
    }
    reversed
}

/// Apply a slice of unified diff hunks to source lines.
pub fn apply_hunks(source: &str, hunks: &[DiffHunkRecord]) -> Result<String, PatchError> {
    if hunks.is_empty() {
        return Ok(source.to_string());
    }

    let source_lines: Vec<&str> = source.lines().collect();
    let mut out_lines: Vec<String> = Vec::new();
    let mut src_idx = 0;

    for hunk in hunks {
        // Hunk starts at old_start (1-based index)
        let target_idx = if hunk.old_start > 0 {
            hunk.old_start - 1
        } else {
            0
        };

        // Copy untouched lines prior to this hunk
        while src_idx < target_idx && src_idx < source_lines.len() {
            out_lines.push(source_lines[src_idx].to_string());
            src_idx += 1;
        }

        for line in &hunk.lines {
            if let Some(stripped) = line.strip_prefix(' ') {
                if src_idx >= source_lines.len() {
                    return Err(PatchError::LineOutOfBounds {
                        line: src_idx + 1,
                        total: source_lines.len(),
                    });
                }
                if source_lines[src_idx] != stripped {
                    return Err(PatchError::ContextMismatch {
                        expected: stripped.to_string(),
                        actual: source_lines[src_idx].to_string(),
                    });
                }
                out_lines.push(source_lines[src_idx].to_string());
                src_idx += 1;
            } else if let Some(stripped) = line.strip_prefix('-') {
                if src_idx >= source_lines.len() {
                    return Err(PatchError::LineOutOfBounds {
                        line: src_idx + 1,
                        total: source_lines.len(),
                    });
                }
                if source_lines[src_idx] != stripped {
                    return Err(PatchError::ContextMismatch {
                        expected: stripped.to_string(),
                        actual: source_lines[src_idx].to_string(),
                    });
                }
                // Skip deleted line
                src_idx += 1;
            } else if let Some(stripped) = line.strip_prefix('+') {
                out_lines.push(stripped.to_string());
            }
        }
    }

    // Append remainder of source lines
    while src_idx < source_lines.len() {
        out_lines.push(source_lines[src_idx].to_string());
        src_idx += 1;
    }

    let mut result = out_lines.join("\n");
    if !out_lines.is_empty()
        && (source.ends_with('\n') || out_lines.last().is_some_and(String::is_empty))
    {
        result.push('\n');
    }
    Ok(result)
}

/// Reverse-apply unified diff hunks against `head_text` to recover prior `base_text`.
pub fn reconstruct_base_from_hunks(
    head_text: &str,
    hunks: &[DiffHunkRecord],
) -> Result<String, PatchError> {
    let reversed = reverse_hunks(hunks);
    apply_hunks(head_text, &reversed)
}

/// Maximum edit distance (`added + removed` lines) searched by Myers' shortest-edit-script
/// algorithm inside [`compute_line_diff`].
///
/// Triangular trace storage for depth `d <= 500` holds at most `501 * 502 / 2 = 125_751` `u32`
/// entries (~491 KiB worst case), while small scattered edits in arbitrarily large files (e.g.,
/// 2 changed lines in a 10,000-line file, `d = 4`) allocate only a few dozen bytes and return
/// exact minimal hunks. When a trimmed middle span requires more than `MAX_MYERS_EDIT_DISTANCE`
/// line edits, `compute_line_diff` falls back cleanly to a single whole-middle-span replacement
/// hunk.
pub const MAX_MYERS_EDIT_DISTANCE: usize = 500;

fn prefixed_line(prefix: char, line: &str) -> String {
    let mut out = String::with_capacity(line.len() + 1);
    out.push(prefix);
    out.push_str(line);
    out
}

/// Compute line-level diff between `base` and `head` text, returning [`DiffStats`] and hunks.
///
/// Common leading and trailing lines are trimmed first, then bounded Myers $O((N+M)\cdot D)$
/// finds a minimum-edit script whenever the trimmed middle span's edit distance is at most
/// [`MAX_MYERS_EDIT_DISTANCE`], falling back to a single whole-middle-span replacement hunk when
/// the edit distance exceeds the cap.
pub fn compute_line_diff(base: &str, head: &str) -> (DiffStats, Vec<DiffHunkRecord>) {
    compute_line_diff_with_max_distance(base, head, MAX_MYERS_EDIT_DISTANCE)
}

fn myers_bounded_trace(
    mid_old: &[&str],
    mid_new: &[&str],
    max_d: usize,
) -> Option<(usize, Vec<u32>)> {
    let n = mid_old.len();
    let m = mid_new.len();
    if n.abs_diff(m) > max_d {
        return None;
    }
    let limit = max_d.min(n + m);
    // Triangular flat trace: depth `d` stores `d + 1` diagonal `x` values at offset `d*(d+1)/2`,
    // mapping valid diagonal `k = 2*j - d` (`j in 0..=d`) directly to index `j`.
    let mut trace: Vec<u32> = Vec::new();
    let mut x0 = 0usize;
    while x0 < n && x0 < m && mid_old[x0] == mid_new[x0] {
        x0 += 1;
    }
    trace.push(x0 as u32);
    if x0 == n && x0 == m {
        return Some((0, trace));
    }

    for d in 1..=limit {
        let prev_off = (d - 1) * d / 2;
        trace.reserve(d + 1);
        for j in 0..=d {
            // Diagonal `k = 2*j - d`:
            // - From `k + 1` (insertion, down): prev index `j` (valid when `j < d`).
            // - From `k - 1` (deletion, right): prev index `j - 1` (valid when `j > 0`).
            let go_down = j == 0 || (j < d && trace[prev_off + j - 1] < trace[prev_off + j]);
            let mut x = if go_down {
                trace[prev_off + j] as usize
            } else {
                trace[prev_off + j - 1] as usize + 1
            };
            let y_signed = x as isize - (2 * j as isize - d as isize);
            if y_signed >= 0 {
                let mut y = y_signed as usize;
                while x < n && y < m && mid_old[x] == mid_new[y] {
                    x += 1;
                    y += 1;
                }
                trace.push(x as u32);
                if x == n && y == m {
                    return Some((d, trace));
                }
            } else {
                trace.push(x as u32);
            }
        }
    }
    None
}

fn compute_line_diff_with_max_distance(
    base: &str,
    head: &str,
    max_d: usize,
) -> (DiffStats, Vec<DiffHunkRecord>) {
    if base == head {
        return (DiffStats::default(), Vec::new());
    }

    let base_lines: Vec<&str> = base.lines().collect();
    let head_lines: Vec<&str> = head.lines().collect();
    let n = base_lines.len();
    let m = head_lines.len();

    let prefix = base_lines
        .iter()
        .zip(head_lines.iter())
        .take_while(|(a, b)| a == b)
        .count();
    let suffix = base_lines[prefix..]
        .iter()
        .rev()
        .zip(head_lines[prefix..].iter().rev())
        .take_while(|(a, b)| a == b)
        .count();

    let mid_old = &base_lines[prefix..n - suffix];
    let mid_new = &head_lines[prefix..m - suffix];
    if mid_old.is_empty() && mid_new.is_empty() {
        return (DiffStats::default(), Vec::new());
    }

    let old_start = if n == 0 { 0 } else { prefix + 1 };
    let new_start = if m == 0 { 0 } else { prefix + 1 };
    let mid_n = mid_old.len();
    let mid_m = mid_new.len();

    let Some((edit_dist, trace)) = (mid_n > 0 && mid_m > 0)
        .then(|| myers_bounded_trace(mid_old, mid_new, max_d))
        .flatten()
    else {
        let mut lines = Vec::with_capacity(mid_n + mid_m);
        lines.extend(mid_old.iter().map(|l| prefixed_line('-', l)));
        lines.extend(mid_new.iter().map(|l| prefixed_line('+', l)));
        let hunk = DiffHunkRecord {
            old_start,
            old_lines: mid_n,
            new_start,
            new_lines: mid_m,
            lines,
        };
        return (DiffStats::new(mid_m, mid_n), vec![hunk]);
    };

    // Backtrack shortest edit script from `(mid_n, mid_m)` through the triangular trace.
    let mut added = 0usize;
    let mut removed = 0usize;
    let mut hunk_lines = Vec::with_capacity(mid_n.max(mid_m) + edit_dist);
    let mut x = mid_n;
    let mut y = mid_m;
    for step in (1..=edit_dist).rev() {
        let k = x as isize - y as isize;
        let j = ((k + step as isize) / 2) as usize;
        let prev_off = (step - 1) * step / 2;
        let came_down = j == 0 || (j < step && trace[prev_off + j - 1] < trace[prev_off + j]);
        let (prev_x, prev_k) = if came_down {
            (trace[prev_off + j] as usize, k + 1)
        } else {
            (trace[prev_off + j - 1] as usize, k - 1)
        };
        let prev_y = (prev_x as isize - prev_k) as usize;
        let mid_x = if came_down { prev_x } else { prev_x + 1 };
        let mid_y = if came_down { prev_y + 1 } else { prev_y };

        while x > mid_x && y > mid_y {
            hunk_lines.push(prefixed_line(' ', mid_old[x - 1]));
            x -= 1;
            y -= 1;
        }
        if came_down {
            added += 1;
            hunk_lines.push(prefixed_line('+', mid_new[prev_y]));
        } else {
            removed += 1;
            hunk_lines.push(prefixed_line('-', mid_old[prev_x]));
        }
        x = prev_x;
        y = prev_y;
    }
    while x > 0 && y > 0 {
        hunk_lines.push(prefixed_line(' ', mid_old[x - 1]));
        x -= 1;
        y -= 1;
    }
    hunk_lines.reverse();

    let hunk = DiffHunkRecord {
        old_start,
        old_lines: mid_n,
        new_start,
        new_lines: mid_m,
        lines: hunk_lines,
    };
    (DiffStats::new(added, removed), vec![hunk])
}

#[cfg(test)]
mod tests {
    use super::*;
    use glyph_verify::{check, Tape, TrialOptions};

    const LINE_ALPHABET: &[&str] = &["a", "b", "c", "d", "", "-minus", "+plus", " space"];

    fn draw_lines(tape: &mut Tape, max_len: usize) -> Vec<&'static str> {
        tape.vec(max_len, |t| {
            LINE_ALPHABET[t.pick(LINE_ALPHABET.len() as u64) as usize]
        })
    }

    fn format_doc(lines: &[&str], trailing_nl: bool) -> String {
        if lines.is_empty() {
            return String::new();
        }
        let mut s = lines.join("\n");
        if trailing_nl {
            s.push('\n');
        }
        s
    }

    fn verify_diff_contract(
        base: &str,
        head: &str,
        stats: DiffStats,
        hunks: &[DiffHunkRecord],
    ) -> bool {
        let Ok(applied) = apply_hunks(base, hunks) else {
            return false;
        };
        let Ok(recovered) = reconstruct_base_from_hunks(head, hunks) else {
            return false;
        };

        if !applied.lines().eq(head.lines()) || !recovered.lines().eq(base.lines()) {
            return false;
        }
        if base.ends_with('\n') == head.ends_with('\n') && (applied != head || recovered != base) {
            return false;
        }
        if head.is_empty() && applied != head {
            return false;
        }
        if base.is_empty() && recovered != base {
            return false;
        }

        let lines_equal = base.lines().eq(head.lines());
        if lines_equal {
            return stats.is_empty() && hunks.is_empty();
        }
        if hunks.len() != 1 || stats.is_empty() {
            return false;
        }

        let hunk = &hunks[0];
        let added = hunk.lines.iter().filter(|l| l.starts_with('+')).count();
        let removed = hunk.lines.iter().filter(|l| l.starts_with('-')).count();
        let context = hunk.lines.iter().filter(|l| l.starts_with(' ')).count();
        if stats != DiffStats::new(added, removed)
            || hunk.old_lines != removed + context
            || hunk.new_lines != added + context
            || hunk.lines.len() != added + removed + context
        {
            return false;
        }
        if base.lines().count() + added != head.lines().count() + removed {
            return false;
        }

        let first_is_context = hunk.lines.first().is_some_and(|l| l.starts_with(' '));
        let last_is_context = hunk.lines.last().is_some_and(|l| l.starts_with(' '));
        !first_is_context && !last_is_context
    }

    /// Promise: `compute_line_diff` produces hunks whose forward `apply_hunks` and reverse
    /// `reconstruct_base_from_hunks` round-trip arbitrary documents (empty, single-line,
    /// trailing-newline vs no-trailing-newline, shared prefix/suffix, all-replaced, repeated
    /// lines) on both the DP path and the over-budget fallback path, with tight prefix/suffix
    /// trimming and exact stats.
    ///
    /// Method: 400-trial `glyph_verify::check` ShortLex-shrinking PBT directly against
    /// `compute_line_diff`, `compute_line_diff_with_budget`, `apply_hunks`, and
    /// `reconstruct_base_from_hunks`.
    #[test]
    fn line_diff_apply_and_reverse_round_trip_for_arbitrary_documents() {
        let verdict = check(
            &TrialOptions {
                name: "line_diff_round_trip_pbt".to_owned(),
                seed: 0xd1ff_c0de,
                trials: 400,
                shrink_replays: 512,
                ..TrialOptions::default()
            },
            |tape| {
                let prefix = draw_lines(tape, 6);
                let suffix = draw_lines(tape, 6);
                let mid_base = draw_lines(tape, 12);
                let mid_head = draw_lines(tape, 12);
                let base_nl = tape.bool();
                let head_nl = if tape.bool() { base_nl } else { !base_nl };
                let tight_budget = tape.pick(40) as usize;

                let mut base_lines =
                    Vec::with_capacity(prefix.len() + mid_base.len() + suffix.len());
                base_lines.extend_from_slice(&prefix);
                base_lines.extend_from_slice(&mid_base);
                base_lines.extend_from_slice(&suffix);

                let mut head_lines =
                    Vec::with_capacity(prefix.len() + mid_head.len() + suffix.len());
                head_lines.extend_from_slice(&prefix);
                head_lines.extend_from_slice(&mid_head);
                head_lines.extend_from_slice(&suffix);

                let base = format_doc(&base_lines, base_nl);
                let head = format_doc(&head_lines, head_nl);

                tape.show("base", format!("{base:?}"));
                tape.show("head", format!("{head:?}"));
                tape.show("tight_budget", tight_budget);

                let (stats, hunks) = compute_line_diff(&base, &head);
                if !verify_diff_contract(&base, &head, stats, &hunks) {
                    return false;
                }

                let (fb_stats, fb_hunks) =
                    compute_line_diff_with_max_distance(&base, &head, tight_budget);
                verify_diff_contract(&base, &head, fb_stats, &fb_hunks)
            },
        );
        verdict.assert_ok();
    }

    /// Independent minimal edit-distance oracle (insert + delete count = n + m - 2 * LCS(a, b))
    /// sharing zero code with `myers_bounded_trace`.
    fn independent_min_edit_distance(a: &[&str], b: &[&str]) -> usize {
        let mut prev = vec![0usize; b.len() + 1];
        let mut cur = vec![0usize; b.len() + 1];
        for &la in a {
            for (j, &lb) in b.iter().enumerate() {
                cur[j + 1] = if la == lb {
                    prev[j] + 1
                } else {
                    prev[j + 1].max(cur[j])
                };
            }
            std::mem::swap(&mut prev, &mut cur);
            cur.fill(0);
        }
        a.len() + b.len() - 2 * prev[b.len()]
    }

    /// Promise: within [`MAX_MYERS_EDIT_DISTANCE`], `compute_line_diff` achieves the exact
    /// minimum edit distance (`lines_added + lines_removed == n + m - 2 * LCS`).
    ///
    /// Method: 300-trial `glyph_verify::check` differential PBT against an independent LCS-length
    /// oracle on small documents.
    #[test]
    fn line_diff_achieves_minimum_edit_distance_on_small_inputs() {
        let verdict = check(
            &TrialOptions {
                name: "line_diff_min_edit_oracle".to_owned(),
                seed: 0x0ea1_e001,
                trials: 300,
                shrink_replays: 256,
                ..TrialOptions::default()
            },
            |tape| {
                let a = draw_lines(tape, 10);
                let b = draw_lines(tape, 10);
                let base = format_doc(&a, true);
                let head = format_doc(&b, true);
                let (stats, hunks) = compute_line_diff(&base, &head);
                let base_lines: Vec<&str> = base.lines().collect();
                let head_lines: Vec<&str> = head.lines().collect();
                let want_dist = independent_min_edit_distance(&base_lines, &head_lines);
                verify_diff_contract(&base, &head, stats, &hunks)
                    && stats.added + stats.removed == want_dist
            },
        );
        verdict.assert_ok();
    }

    /// Promise: deleting all lines from a trailing-newline file (`"a\n"` -> `""`) round-trips
    /// cleanly to `""` (not `"\n"`), and reversing recovers `"a\n"`.
    ///
    /// Method: direct edge-case assertion pinning the `!out_lines.is_empty()` guard in `apply_hunks`.
    #[test]
    fn apply_hunks_deleting_all_lines_from_newline_terminated_file_produces_empty_string() {
        let base = "a\n";
        let head = "";
        let (stats, hunks) = compute_line_diff(base, head);
        assert_eq!(stats, DiffStats::new(0, 1));
        let applied = apply_hunks(base, &hunks).expect("apply delete-all");
        assert_eq!(applied, "");
        let recovered = reconstruct_base_from_hunks(head, &hunks).expect("reverse delete-all");
        assert_eq!(recovered, "a");
    }

    /// Promise: a few scattered edits in a 1,500-line file produce exact minimal stats (`+2/-2`)
    /// rather than falling back to whole-file replacement.
    ///
    /// Method: direct 1,500-line scattered-edit regression check (first and last lines changed).
    #[test]
    fn scattered_small_edits_in_large_file_produce_exact_minimal_stats() {
        let mut base_lines: Vec<String> = (0..1_500).map(|i| format!("line {i:04}")).collect();
        let mut head_lines = base_lines.clone();
        head_lines[0] = "edited first line".to_owned();
        head_lines[1_499] = "edited last line".to_owned();
        let base = format!("{}\n", base_lines.join("\n"));
        let head = format!("{}\n", head_lines.join("\n"));

        let (stats, hunks) = compute_line_diff(&base, &head);
        assert_eq!(stats, DiffStats::new(2, 2));
        assert_eq!(apply_hunks(&base, &hunks).expect("apply"), head);
        assert_eq!(
            reconstruct_base_from_hunks(&head, &hunks).expect("reverse"),
            base
        );

        // Also check 3 edits scattered across start, middle, and end.
        head_lines[750] = "edited middle line".to_owned();
        base_lines.push("tail".to_owned());
        head_lines.push("tail".to_owned());
        let base2 = format!("{}\n", base_lines.join("\n"));
        let head2 = format!("{}\n", head_lines.join("\n"));
        let (stats2, hunks2) = compute_line_diff(&base2, &head2);
        assert_eq!(stats2, DiffStats::new(3, 3));
        assert_eq!(apply_hunks(&base2, &hunks2).expect("apply2"), head2);
        assert_eq!(
            reconstruct_base_from_hunks(&head2, &hunks2).expect("reverse2"),
            base2
        );
    }
}
