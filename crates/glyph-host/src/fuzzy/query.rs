//! `fzf` extended query parser and zero-allocation evaluator.
//!
//! Adapted from `anomalyco/blood` (`pkg/fuzzy/fuzzy_query.blood`, MIT License), extended with
//! `fzf` `|` OR term-sets (conjunctive normal form: AND of `|`-separated OR clauses) and
//! multi-field weighted scoring with per-field [`MatchMode`].
//!
//! Supported syntax:
//! - Whitespace-separated AND terms, standalone `|` OR operator (`a | b`, `^core go$ | rb$ | py$`)
//! - `foo`: fuzzy subsequence (or exact substring under [`QueryMode::Exact`])
//! - `'foo`: exact contiguous substring (flips to fuzzy under [`QueryMode::Exact`])
//! - `'foo'`: exact word-boundary match (`len > 2`, bounded by edges or non-alphanumeric chars)
//! - `^foo`: prefix match (trims leading whitespace unless needle starts with whitespace)
//! - `foo$`: suffix match (trims trailing whitespace unless needle ends with whitespace)
//! - `^foo$`: whole-field exact match
//! - `!foo`: inverse-exact (rejects contiguous substring match, matching `fzf`)
//! - `!'foo`: inverse-fuzzy (rejects fuzzy subsequence match, matching `fzf` 0.75.0)
//! - `!'foo'`: inverse-boundary
//! - `!^foo`, `!foo$`, `!^foo$`: inverse prefix / suffix / whole
//! - `\ ` escapes a literal ASCII space inside a token; standalone `\|` escapes a literal `|`.

use super::gotoh::{
    boundary_bonus_str, fold_char, is_subsequence, is_word_separator, resolve_case_fold, CaseFold,
    CaseMode, DpBufs, ANCHOR_BONUS, BONUS_CONSECUTIVE, PENALTY_CASE, SCORE_MATCH,
};
use super::MatchMode;

/// How bare (unprefixed) words in an `fzf` query are matched.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum QueryMode {
    /// Default `fzf` mode: bare words are fuzzy subsequences and `'word` flips to exact.
    #[default]
    Fuzzy,
    /// `fzf --exact` mode: bare words are contiguous substrings and `'word` flips back to fuzzy.
    Exact,
}

/// Shape of one parsed `fzf` extended-search term.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TermKind {
    /// Fuzzy subsequence (`foo`, or `!'foo` when negated).
    Fuzzy,
    /// Contiguous substring (`'foo`, or `!foo` when negated).
    Exact,
    /// Contiguous word-boundary match (`'foo'`, or `!'foo'` when negated).
    Boundary,
    /// Prefix match (`^foo`, or `!^foo` when negated).
    Prefix,
    /// Suffix match (`foo$`, or `!foo$` when negated).
    Suffix,
    /// Whole-field exact match (`^foo$`, or `!^foo$` when negated).
    Whole,
}

/// One owned parsed term returned by [`parse_query`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct QueryTerm {
    /// Operator kind (`Fuzzy`, `Exact`, `Boundary`, `Prefix`, `Suffix`, `Whole`).
    pub kind: TermKind,
    /// Whether `!` negates this term.
    pub negate: bool,
    /// Decoded term text (after stripping syntax markers and decoding `\ ` escapes).
    pub text: String,
}

/// Parsed `fzf` extended query in conjunctive normal form (AND of OR-sets).
///
/// Each inner `Vec<QueryTerm>` is an OR-group (`a | b`); all groups must match (AND).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ParsedQuery {
    /// Conjunction of disjunctions: every group is OR-ed, all groups are AND-ed.
    pub term_sets: Vec<Vec<QueryTerm>>,
}

/// Parse `query` into an owned [`ParsedQuery`] using `fzf` extended-search syntax.
#[must_use]
pub fn parse_query(query: &str, mode: QueryMode) -> ParsedQuery {
    let mut bufs = QueryBufs::default();
    bufs.prepare(query, mode, CaseMode::Insensitive);
    let mut term_sets = Vec::with_capacity(bufs.sets.len());
    for &(start, end) in &bufs.sets {
        let mut group = Vec::with_capacity(end - start);
        for term in &bufs.terms[start..end] {
            group.push(QueryTerm {
                kind: term.kind,
                negate: term.negate,
                text: bufs.term_str(term).to_owned(),
            });
        }
        term_sets.push(group);
    }
    ParsedQuery { term_sets }
}

/// Where an [`InternalTerm`]'s decoded slice lives inside [`QueryBufs`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum TextSource {
    /// Slice `[start..end)` of `QueryBufs::query_buf` (zero-copy).
    Raw(usize, usize),
    /// Slice `[start..end)` of `QueryBufs::unescaped_buf` (for `\ ` or standalone `\|`).
    Unescaped(usize, usize),
}

/// Which edges of a candidate string to trim of Unicode whitespace before anchored matching.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum EdgeTrim {
    Keep,
    Left,
    Right,
    Both,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct InternalTerm {
    kind: TermKind,
    negate: bool,
    source: TextSource,
    fold: CaseFold,
    char_len: usize,
    trim: EdgeTrim,
}

#[derive(Clone, Copy, Debug)]
struct RawToken {
    start: usize,
    end: usize,
    has_escape: bool,
}

#[derive(Clone, Copy, Debug)]
struct TermShape {
    kind: TermKind,
    negate: bool,
    from: usize,
    to: usize,
}

/// Reusable zero-allocation parsed-query buffers owned by [`super::FuzzyScratch`].
#[derive(Clone, Debug, Default)]
pub(super) struct QueryBufs {
    /// Copy of the most recently prepared raw query string (retains capacity across calls).
    query_buf: String,
    /// Decoded payload storage for tokens containing `\ ` or standalone `\|` escapes.
    unescaped_buf: String,
    /// Flat list of parsed terms across all OR-sets.
    terms: Vec<InternalTerm>,
    /// Ranges `(start, end)` into `terms`, one per AND-ed OR-set.
    sets: Vec<(usize, usize)>,
    /// Byte span `(start, end)` of `query_buf.trim()` for plain multi-word bonus & catalog tiers.
    trimmed_span: (usize, usize),
    /// True if any extended `fzf` operator (`'`, `^`, `$`, `!`, `|`, `\ `) or `QueryMode::Exact`
    /// changed parsing relative to plain whitespace-separated fuzzy words.
    has_extended_syntax: bool,
    prepared_query_mode: QueryMode,
    prepared_case_mode: CaseMode,
    has_prepared: bool,
}

impl QueryBufs {
    pub(super) fn with_capacity(query_cap: usize) -> Self {
        Self {
            query_buf: String::with_capacity(query_cap),
            unescaped_buf: String::with_capacity(query_cap),
            terms: Vec::with_capacity(16),
            sets: Vec::with_capacity(16),
            trimmed_span: (0, 0),
            has_extended_syntax: false,
            prepared_query_mode: QueryMode::Fuzzy,
            prepared_case_mode: CaseMode::Insensitive,
            has_prepared: false,
        }
    }

    #[inline]
    pub(super) fn has_extended_syntax(&self) -> bool {
        self.has_extended_syntax
    }

    #[inline]
    fn term_str(&self, term: &InternalTerm) -> &str {
        match term.source {
            TextSource::Raw(lo, hi) => &self.query_buf[lo..hi],
            TextSource::Unescaped(lo, hi) => &self.unescaped_buf[lo..hi],
        }
    }

    #[inline]
    fn trimmed_query(&self) -> &str {
        let (lo, hi) = self.trimmed_span;
        &self.query_buf[lo..hi]
    }

    /// Parse `query` into reusable scratch buffers (zero heap allocations once warm).
    pub(super) fn prepare(&mut self, query: &str, query_mode: QueryMode, case_mode: CaseMode) {
        if self.has_prepared
            && self.prepared_query_mode == query_mode
            && self.prepared_case_mode == case_mode
            && self.query_buf == query
        {
            return;
        }
        self.query_buf.clear();
        self.query_buf.push_str(query);
        self.unescaped_buf.clear();
        self.terms.clear();
        self.sets.clear();
        self.prepared_query_mode = query_mode;
        self.prepared_case_mode = case_mode;
        self.has_prepared = true;

        let trimmed = self.query_buf.trim();
        let trim_start = trimmed.as_ptr() as usize - self.query_buf.as_ptr() as usize;
        self.trimmed_span = (trim_start, trim_start + trimmed.len());

        let exact_mode = query_mode == QueryMode::Exact;
        let mut extended = exact_mode;
        let mut at = 0usize;
        let mut pending_or = false;

        while let Some(tok) = next_query_token(&self.query_buf, at) {
            at = tok.end;
            let raw_tok = &self.query_buf[tok.start..tok.end];

            // Standalone `|` joins the previous term-set with the next term (fzf OR).
            if !tok.has_escape && raw_tok == "|" {
                extended = true;
                if !self.sets.is_empty() {
                    pending_or = true;
                }
                continue;
            }

            // Standalone `\|` searches for a literal `|`.
            if !tok.has_escape && raw_tok == r"\|" {
                extended = true;
                let u_lo = self.unescaped_buf.len();
                self.unescaped_buf.push('|');
                let u_hi = self.unescaped_buf.len();
                let kind = if exact_mode {
                    TermKind::Exact
                } else {
                    TermKind::Fuzzy
                };
                let term = InternalTerm {
                    kind,
                    negate: false,
                    source: TextSource::Unescaped(u_lo, u_hi),
                    fold: resolve_case_fold(case_mode, "|"),
                    char_len: 1,
                    trim: EdgeTrim::Keep,
                };
                self.push_term(term, &mut pending_or);
                continue;
            }

            let Some(shape) = classify_term(&self.query_buf, tok.start, tok.end, exact_mode) else {
                // Marker-only token (e.g. `!`, `^`, `'`, `!^`): dropped just like fzf.
                extended = true;
                continue;
            };

            if tok.has_escape
                || shape.negate
                || shape.kind != TermKind::Fuzzy
                || shape.from != tok.start
                || shape.to != tok.end
            {
                extended = true;
            }

            let (source, char_len, fold, trim) = if tok.has_escape {
                let u_lo = self.unescaped_buf.len();
                decode_escaped_spaces_into(
                    &self.query_buf[shape.from..shape.to],
                    &mut self.unescaped_buf,
                );
                let u_hi = self.unescaped_buf.len();
                let text = &self.unescaped_buf[u_lo..u_hi];
                (
                    TextSource::Unescaped(u_lo, u_hi),
                    text.chars().count(),
                    resolve_case_fold(case_mode, text),
                    edge_trim_of(shape.kind, text),
                )
            } else {
                let text = &self.query_buf[shape.from..shape.to];
                (
                    TextSource::Raw(shape.from, shape.to),
                    text.chars().count(),
                    resolve_case_fold(case_mode, text),
                    edge_trim_of(shape.kind, text),
                )
            };

            let term = InternalTerm {
                kind: shape.kind,
                negate: shape.negate,
                source,
                fold,
                char_len,
                trim,
            };
            self.push_term(term, &mut pending_or);
        }

        self.has_extended_syntax = extended;
    }

    #[inline]
    fn push_term(&mut self, term: InternalTerm, pending_or: &mut bool) {
        let idx = self.terms.len();
        self.terms.push(term);
        if *pending_or {
            if let Some(last) = self.sets.last_mut() {
                last.1 = idx + 1;
            } else {
                self.sets.push((idx, idx + 1));
            }
            *pending_or = false;
        } else {
            self.sets.push((idx, idx + 1));
        }
    }

    /// Evaluate the prepared `fzf` query against a single candidate line (zero allocations).
    pub(super) fn score_line(&self, hay: &str, dp: &mut DpBufs) -> Option<i32> {
        if self.sets.is_empty() {
            return Some(0);
        }
        let mut total = 0i32;
        for &(start, end) in &self.sets {
            let mut best_in_or: Option<i32> = None;
            for term in &self.terms[start..end] {
                if let Some(s) = self.eval_term_line(term, hay, dp) {
                    best_in_or = Some(best_in_or.map_or(s, |prev| prev.max(s)));
                }
            }
            total = total.saturating_add(best_in_or?);
        }
        Some(total)
    }

    fn eval_term_line(&self, term: &InternalTerm, hay: &str, dp: &mut DpBufs) -> Option<i32> {
        let needle = self.term_str(term);
        let sub = trim_edges(hay, term.trim);
        if term.negate {
            let matched = match term.kind {
                TermKind::Fuzzy => is_subsequence(needle, sub, term.fold),
                TermKind::Exact => {
                    find_substring(needle, sub, term.fold == CaseFold::Fold, false, false).is_some()
                }
                TermKind::Boundary => {
                    find_substring(needle, sub, term.fold == CaseFold::Fold, true, false).is_some()
                }
                TermKind::Prefix => {
                    prefix_match(needle, sub, term.fold == CaseFold::Fold).is_some()
                }
                TermKind::Suffix => {
                    suffix_match(needle, sub, term.fold == CaseFold::Fold).is_some()
                }
                TermKind::Whole => eq_match(needle, sub, term.fold == CaseFold::Fold).is_some(),
            };
            return (!matched).then_some(0);
        }

        let fold = term.fold == CaseFold::Fold;
        match term.kind {
            TermKind::Fuzzy => dp.score(needle, sub, term.fold, None),
            TermKind::Exact => {
                let (at, _, mismatches, _) = find_substring(needle, sub, fold, false, false)?;
                Some(anchor_hit_score(sub, at, term.char_len, mismatches))
            }
            TermKind::Boundary => {
                let (at, _, mismatches, _) = find_substring(needle, sub, fold, true, false)?;
                Some(anchor_hit_score(sub, at, term.char_len, mismatches))
            }
            TermKind::Prefix => {
                let (_, mismatches) = prefix_match(needle, sub, fold)?;
                Some(anchor_hit_score(sub, 0, term.char_len, mismatches))
            }
            TermKind::Suffix => {
                let (at, mismatches) = suffix_match(needle, sub, fold)?;
                Some(anchor_hit_score(sub, at, term.char_len, mismatches))
            }
            TermKind::Whole => {
                let mismatches = eq_match(needle, sub, fold)?;
                Some(anchor_hit_score(sub, 0, term.char_len, mismatches))
            }
        }
    }

    /// Evaluate the prepared `fzf` query across weighted multi-field candidates (Stage Settings
    /// and general multi-field pickers) with zero heap allocations.
    ///
    /// - Positive terms match if ANY field matches (keeping max `term_score + field_weight`).
    /// - Negated terms (`!term`, `!'term`, `!^prefix`, `!suffix$`, ...) reject a candidate if
    ///   **ANY** field matches the negated predicate.
    /// - OR groups (`a | b`) accept if at least one branch matches (keeping max score).
    pub(super) fn score_fields(
        &self,
        fields: &[(&str, i32, MatchMode)],
        dp: &mut DpBufs,
    ) -> Option<i32> {
        if self.sets.is_empty() {
            return Some(0);
        }
        if fields.iter().all(|(text, _, _)| text.is_empty()) {
            return None;
        }

        let mut total = 0i32;
        for &(start, end) in &self.sets {
            let mut best_in_or: Option<i32> = None;
            for term in &self.terms[start..end] {
                let res = if term.negate {
                    let any_matched = fields.iter().any(|&(text, _, mode)| {
                        !text.is_empty() && self.term_matches_field(term, text, mode)
                    });
                    (!any_matched).then_some(0)
                } else {
                    fields
                        .iter()
                        .filter(|(text, _, _)| !text.is_empty())
                        .filter_map(|&(text, weight, mode)| {
                            self.score_positive_term_on_field(term, text, mode, dp)
                                .map(|s| s.saturating_add(weight))
                        })
                        .max()
                };
                if let Some(s) = res {
                    best_in_or = Some(best_in_or.map_or(s, |prev| prev.max(s)));
                }
            }
            total = total.saturating_add(best_in_or?);
        }

        // Preserve Stage Settings' multi-word bonus when the full plain query also matches a
        // single field contiguously or fuzzily.
        if !self.has_extended_syntax && self.sets.len() > 1 {
            let full = self.trimmed_query();
            let full_term = InternalTerm {
                kind: TermKind::Fuzzy,
                negate: false,
                source: TextSource::Raw(self.trimmed_span.0, self.trimmed_span.1),
                fold: resolve_case_fold(self.prepared_case_mode, full),
                char_len: full.chars().count(),
                trim: EdgeTrim::Keep,
            };
            if let Some(full_bonus) = fields
                .iter()
                .filter(|(text, _, _)| !text.is_empty())
                .filter_map(|&(text, weight, mode)| {
                    self.score_positive_term_on_field(&full_term, text, mode, dp)
                        .map(|s| s.saturating_add(weight) / 2)
                })
                .max()
            {
                total = total.saturating_add(full_bonus);
            }
        }

        Some(total)
    }

    /// Fast boolean match check for negated terms on one candidate field (skips DP scoring).
    fn term_matches_field(&self, term: &InternalTerm, field: &str, mode: MatchMode) -> bool {
        let needle = self.term_str(term);
        let fold = term.fold == CaseFold::Fold;
        if mode == MatchMode::CategoryPrefix {
            if term.char_len < 3 {
                return false;
            }
            let sub = trim_edges(field, term.trim);
            return match term.kind {
                TermKind::Fuzzy | TermKind::Exact | TermKind::Prefix => {
                    prefix_match(needle, sub, fold).is_some()
                }
                TermKind::Boundary | TermKind::Suffix | TermKind::Whole => {
                    eq_match(needle, sub, fold).is_some()
                }
            };
        }

        let sub = trim_edges(field, term.trim);
        match term.kind {
            TermKind::Fuzzy => {
                if mode == MatchMode::Substring {
                    find_substring(needle, sub, fold, false, false).is_some()
                } else {
                    is_subsequence(needle, sub, term.fold)
                }
            }
            TermKind::Exact => find_substring(needle, sub, fold, false, false).is_some(),
            TermKind::Boundary => find_substring(needle, sub, fold, true, false).is_some(),
            TermKind::Prefix => prefix_match(needle, sub, fold).is_some(),
            TermKind::Suffix => suffix_match(needle, sub, fold).is_some(),
            TermKind::Whole => eq_match(needle, sub, fold).is_some(),
        }
    }

    /// Score one positive term against one field respecting [`MatchMode`] and strict tier ordering:
    /// exact (`10_000`) > prefix (`8_000`) > word-boundary (`6_000`) > substring (`4_000`) >
    /// optimal two-state Gotoh DP (`1..=2_500`).
    fn score_positive_term_on_field(
        &self,
        term: &InternalTerm,
        field: &str,
        mode: MatchMode,
        dp: &mut DpBufs,
    ) -> Option<i32> {
        let needle = self.term_str(term);
        if needle.is_empty() {
            return Some(0);
        }
        let fold = term.fold == CaseFold::Fold;
        let sub = trim_edges(field, term.trim);

        if mode == MatchMode::CategoryPrefix {
            if term.char_len < 3 {
                return None;
            }
            return match term.kind {
                TermKind::Fuzzy | TermKind::Exact | TermKind::Prefix => {
                    if let Some(mm) = eq_match(needle, sub, fold) {
                        return Some(10_000 - (mm.min(50) as i32));
                    }
                    let (end, mm) = prefix_match(needle, sub, fold)?;
                    let excess = char_count(&sub[end..]).min(500) as i32;
                    Some(8_000 - excess - (mm.min(50) as i32))
                }
                TermKind::Boundary | TermKind::Suffix | TermKind::Whole => {
                    let mm = eq_match(needle, sub, fold)?;
                    Some(10_000 - (mm.min(50) as i32))
                }
            };
        }

        match term.kind {
            TermKind::Whole => {
                let mm = eq_match(needle, sub, fold)?;
                Some(10_000 - (mm.min(50) as i32))
            }
            TermKind::Prefix => {
                let (end, mm) = prefix_match(needle, sub, fold)?;
                if end == sub.len() {
                    Some(10_000 - (mm.min(50) as i32))
                } else {
                    let excess = char_count(&sub[end..]).min(500) as i32;
                    Some(8_000 - excess - (mm.min(50) as i32))
                }
            }
            TermKind::Suffix => {
                let (start, mm) = suffix_match(needle, sub, fold)?;
                if start == 0 {
                    Some(10_000 - (mm.min(50) as i32))
                } else {
                    let offset = char_count(&sub[..start]).min(500) as i32;
                    Some(7_000 - offset - (mm.min(50) as i32))
                }
            }
            TermKind::Boundary => {
                let (start, end, mm, _) = find_substring(needle, sub, fold, true, true)?;
                if start == 0 && end == sub.len() {
                    Some(10_000 - (mm.min(50) as i32))
                } else if start == 0 {
                    let excess = char_count(&sub[end..]).min(500) as i32;
                    Some(8_000 - excess - (mm.min(50) as i32))
                } else {
                    let offset = char_count(&sub[..start]).min(500) as i32;
                    Some(6_000 - offset - (mm.min(50) as i32))
                }
            }
            TermKind::Exact | TermKind::Fuzzy => {
                if let Some(mm) = eq_match(needle, sub, fold) {
                    return Some(10_000 - (mm.min(50) as i32));
                }
                if let Some((end, mm)) = prefix_match(needle, sub, fold) {
                    let excess = char_count(&sub[end..]).min(500) as i32;
                    return Some(8_000 - excess - (mm.min(50) as i32));
                }
                if let Some((start, _, mm, at_boundary)) =
                    find_substring(needle, sub, fold, false, true)
                {
                    let penalty = char_count(&sub[..start]).min(500) as i32;
                    let base = if at_boundary { 6_000 } else { 4_000 };
                    return Some(base - penalty - (mm.min(50) as i32));
                }
                if term.kind == TermKind::Exact || mode == MatchMode::Substring {
                    return None;
                }
                let raw = dp.score(needle, sub, term.fold, None)?;
                Some(normalize_gotoh_tier(raw))
            }
        }
    }
}

/// Which tier of [`super::FuzzyScratch::score_prepared_catalog_detailed`] matched a Stage Command Palette entry.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CatalogMatchTier {
    /// Whole-label exact match (`5_000`).
    Exact,
    /// Label prefix match (`3_800..=4_000`).
    Prefix,
    /// Every query word matched a word boundary in `label` (`2_850..=3_000`).
    WordBoundary,
    /// Every query word matched a substring in `label` (`1_850..=2_000+`).
    Substring,
    /// Every query word matched `label` via substring or Gotoh DP fuzzy subsequence (`840..=1_800`).
    LabelFuzzy,
    /// Matched via category or secondary `extra_blob` metadata (substring or per-token Gotoh fuzzy).
    Metadata,
    /// Extended `fzf` syntax query that matched `label` directly.
    ExtendedLabel,
    /// Extended `fzf` syntax query that matched only via category / `extra_blob` metadata.
    ExtendedMeta,
}

/// Scored palette catalog match carrying both its numeric rank and the tier that produced it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct CatalogScore {
    pub score: i32,
    pub tier: CatalogMatchTier,
}

impl QueryBufs {
    /// Score a Stage Command Palette catalog item against the prepared query, preserving exact
    /// plain-query tier ordering (`exact 5000 > prefix 4000 > word-boundary 3000 > substring 2000 >
    /// optimal Gotoh DP fuzzy subsequence 1100 > category / metadata substring 900 > per-token
    /// metadata Gotoh DP fuzzy 550`) and returning the matched [`CatalogMatchTier`].
    pub(super) fn score_catalog_detailed(
        &self,
        label: &str,
        category_label: &str,
        extra_blob: Option<&str>,
        dp: &mut DpBufs,
    ) -> Option<CatalogScore> {
        if self.sets.is_empty() {
            return Some(CatalogScore {
                score: 0,
                tier: CatalogMatchTier::Exact,
            });
        }

        if self.has_extended_syntax {
            let mut fields = [
                (label, 600, MatchMode::Fuzzy),
                (category_label, 200, MatchMode::Substring),
                ("", 0, MatchMode::Substring),
            ];
            let len = match extra_blob {
                Some(blob) if !blob.is_empty() => {
                    fields[2] = (blob, 150, MatchMode::Substring);
                    3
                }
                _ => 2,
            };
            let score = self.score_fields(&fields[..len], dp)?;
            let tier = if self
                .score_fields(&[(label, 600, MatchMode::Fuzzy)], dp)
                .is_some()
            {
                CatalogMatchTier::ExtendedLabel
            } else {
                CatalogMatchTier::ExtendedMeta
            };
            return Some(CatalogScore { score, tier });
        }

        let trimmed = self.trimmed_query();
        let fold = resolve_case_fold(self.prepared_case_mode, trimmed) == CaseFold::Fold;
        let lbl_len = label.len() as i32;

        if eq_match(trimmed, label, fold).is_some() {
            return Some(CatalogScore {
                score: 5_000,
                tier: CatalogMatchTier::Exact,
            });
        }
        if prefix_match(trimmed, label, fold).is_some() {
            return Some(CatalogScore {
                score: 4_000 - lbl_len.min(200),
                tier: CatalogMatchTier::Prefix,
            });
        }

        if self.terms.iter().all(|t| {
            matches_word_boundary_folded(label, self.term_str(t), t.fold == CaseFold::Fold)
        }) {
            return Some(CatalogScore {
                score: 3_000 - lbl_len.min(150),
                tier: CatalogMatchTier::WordBoundary,
            });
        }

        if self.terms.iter().all(|t| {
            find_substring(
                self.term_str(t),
                label,
                t.fold == CaseFold::Fold,
                false,
                false,
            )
            .is_some()
        }) {
            let boundary_bonus = self
                .terms
                .iter()
                .filter(|t| {
                    matches_word_boundary_folded(label, self.term_str(t), t.fold == CaseFold::Fold)
                })
                .count() as i32
                * 40;
            return Some(CatalogScore {
                score: 2_000 + boundary_bonus - lbl_len.min(150),
                tier: CatalogMatchTier::Substring,
            });
        }

        // Optimal Gotoh DP fuzzy subsequence on label when every word matches via substring or >=2-char DP.
        let lbl_chars = char_count(label) as i32;
        let mut fuzzy_sum = 0i32;
        let mut all_label_fuzzy = true;
        for t in &self.terms {
            let w = self.term_str(t);
            let t_fold = t.fold == CaseFold::Fold;
            if find_substring(w, label, t_fold, false, false).is_some() {
                fuzzy_sum += 120;
            } else if t.char_len >= 2 {
                if let Some(raw_dp) = dp.score(w, label, t.fold, None) {
                    fuzzy_sum += normalize_catalog_fuzzy_word(raw_dp) - (lbl_chars / 3).min(40);
                } else {
                    all_label_fuzzy = false;
                    break;
                }
            } else {
                all_label_fuzzy = false;
                break;
            }
        }
        if all_label_fuzzy {
            // When a label carries a ` · <cwd/workspace/id>` suffix, prefer entries whose fuzzy
            // match succeeds inside the primary pane title alone over entries that only matched by
            // borrowing characters (like workspace `1`) from the trailing suffix.
            let primary_label = label.split(" · ").next().unwrap_or(label);
            let suffix_borrow_penalty = if primary_label.len() < label.len()
                && !self.terms.iter().all(|t| {
                    let w = self.term_str(t);
                    let t_fold = t.fold == CaseFold::Fold;
                    find_substring(w, primary_label, t_fold, false, false).is_some()
                        || (t.char_len >= 2 && dp.score(w, primary_label, t.fold, None).is_some())
                }) {
                60
            } else {
                0
            };
            return Some(CatalogScore {
                score: 1_100 + fuzzy_sum.clamp(-200, 700) - suffix_borrow_penalty,
                tier: CatalogMatchTier::LabelFuzzy,
            });
        }

        // Zero-alloc category + app metadata / keyword search (e.g. "fleet", "app fire", "browser").
        let all_in_any_field = self.terms.iter().all(|t| {
            let w = self.term_str(t);
            let t_fold = t.fold == CaseFold::Fold;
            find_substring(w, label, t_fold, false, false).is_some()
                || find_substring(w, category_label, t_fold, false, false).is_some()
                || extra_blob
                    .is_some_and(|blob| find_substring(w, blob, t_fold, false, false).is_some())
        });
        if all_in_any_field {
            let label_hits = self
                .terms
                .iter()
                .filter(|t| {
                    find_substring(
                        self.term_str(t),
                        label,
                        t.fold == CaseFold::Fold,
                        false,
                        false,
                    )
                    .is_some()
                })
                .count() as i32;
            let cat_exact = i32::from(prefix_match(trimmed, category_label, fold).is_some()) * 120;
            return Some(CatalogScore {
                score: 900 + label_hits * 60 + cat_exact - lbl_len.min(120),
                tier: CatalogMatchTier::Metadata,
            });
        }

        // Per-token Gotoh DP fuzzy fallback over `extra_blob` (e.g. `shenplan` matching a hyphenated
        // termd id / agent name / cwd token even when the pane title is a generic shell like `zsh`).
        // Matching per whitespace token avoids noisy cross-tag false positives across unrelated words.
        if let Some(blob) = extra_blob.filter(|b| !b.is_empty()) {
            let mut blob_fuzzy_sum = 0i32;
            let mut all_matched = true;
            for t in &self.terms {
                let w = self.term_str(t);
                let t_fold = t.fold == CaseFold::Fold;
                if find_substring(w, label, t_fold, false, false).is_some()
                    || find_substring(w, category_label, t_fold, false, false).is_some()
                    || find_substring(w, blob, t_fold, false, false).is_some()
                {
                    blob_fuzzy_sum += 120;
                } else if t.char_len >= 2 {
                    let best_label = dp.score(w, label, t.fold, None);
                    let best_tok = blob
                        .split_whitespace()
                        .filter_map(|tok| dp.score(w, tok, t.fold, None))
                        .max();
                    if let Some(raw_dp) = best_label.into_iter().chain(best_tok).max() {
                        blob_fuzzy_sum += normalize_catalog_fuzzy_word(raw_dp);
                    } else {
                        all_matched = false;
                        break;
                    }
                } else {
                    all_matched = false;
                    break;
                }
            }
            if all_matched {
                return Some(CatalogScore {
                    score: 550 + blob_fuzzy_sum.clamp(-150, 200) - lbl_len.min(60),
                    tier: CatalogMatchTier::Metadata,
                });
            }
        }

        None
    }

    pub(super) fn score_catalog(
        &self,
        label: &str,
        category_label: &str,
        extra_blob: Option<&str>,
        dp: &mut DpBufs,
    ) -> Option<i32> {
        self.score_catalog_detailed(label, category_label, extra_blob, dp)
            .map(|hit| hit.score)
    }
}

/// Map raw Gotoh DP score into the `1..=2_500` multi-field fuzzy tier (strictly below the
/// `3_450..=4_000` arbitrary substring tier while preserving monotonic ranking even for wide gaps).
#[inline]
pub(super) fn normalize_gotoh_tier(raw: i32) -> i32 {
    raw.saturating_add(500).clamp(1, 2_500)
}

/// Scale a raw Gotoh DP score for a single word inside [`QueryBufs::score_catalog`]'s fuzzy tier.
///
/// Strictly capped below a contiguous word substring hit (`120`) without adding a constant bias,
/// so a scattered subsequence match can never outrank a contiguous word hit and multi-word
/// queries retain headroom before the tier ceiling (`1_100 + 700 = 1_800 < 1_850` substring min).
#[inline]
fn normalize_catalog_fuzzy_word(raw: i32) -> i32 {
    (raw / 4).clamp(-60, 100)
}

#[inline]
fn anchor_hit_score(hay: &str, start: usize, needle_chars: usize, mismatches: usize) -> i32 {
    let n = needle_chars as i32;
    let consec = BONUS_CONSECUTIVE * (n - 1).max(0);
    let bon = i32::from(boundary_bonus_str(hay, start));
    ANCHOR_BONUS + SCORE_MATCH * n + consec + bon - PENALTY_CASE * (mismatches as i32)
}

#[inline]
fn char_count(s: &str) -> usize {
    if s.is_ascii() {
        s.len()
    } else {
        s.chars().count()
    }
}

/// Scan the next ASCII-whitespace-separated token starting at or after byte `at`, keeping `\ `
/// escaped spaces inside the token (matching `fzf` 0.75.0 / Blood `next_query_token`).
fn next_query_token(query: &str, at: usize) -> Option<RawToken> {
    let bytes = query.as_bytes();
    let n = bytes.len();
    let mut start = at;
    while start < n && bytes[start].is_ascii_whitespace() {
        start += 1;
    }
    if start >= n || !query.is_char_boundary(start) {
        return None;
    }
    let mut i = start;
    let mut has_escape = false;
    while i < n {
        let b = bytes[i];
        if b == b'\\' && i + 1 < n && bytes[i + 1] == b' ' {
            has_escape = true;
            i += 2;
        } else if b.is_ascii_whitespace() {
            break;
        } else {
            i += 1;
        }
    }
    Some(RawToken {
        start,
        end: i,
        has_escape,
    })
}

/// Classify one raw token span into its `fzf` [`TermKind`], negation flag, and payload span.
fn classify_term(raw: &str, start: usize, end: usize, exact_mode: bool) -> Option<TermShape> {
    if start >= end {
        return None;
    }
    let bytes = raw.as_bytes();
    let mut lo = start;
    let mut hi = end;

    let negate = lo < hi && bytes[lo] == b'!';
    if negate {
        lo += 1;
    }
    let tail = hi - lo > 1 && bytes[hi - 1] == b'$';
    if tail {
        hi -= 1;
    }
    let head = lo < hi && bytes[lo] == b'^';
    let quoted = lo < hi && bytes[lo] == b'\'';
    let boundary = quoted && hi - lo > 2 && bytes[hi - 1] == b'\'';
    if head || quoted {
        lo += 1;
    }
    if boundary {
        hi -= 1;
    }
    if hi <= lo || !raw.is_char_boundary(lo) || !raw.is_char_boundary(hi) {
        return None;
    }

    let kind = if boundary {
        TermKind::Boundary
    } else if quoted {
        // `'` flips the default exactness: exact when bare is fuzzy; fuzzy under `--exact` and
        // behind `!` (`!'foo` is `fzf`'s inverse-fuzzy).
        if negate || exact_mode {
            TermKind::Fuzzy
        } else {
            TermKind::Exact
        }
    } else if head && tail {
        TermKind::Whole
    } else if head {
        TermKind::Prefix
    } else if tail {
        TermKind::Suffix
    } else if negate || exact_mode {
        TermKind::Exact
    } else {
        TermKind::Fuzzy
    };

    Some(TermShape {
        kind,
        negate,
        from: lo,
        to: hi,
    })
}

/// Decode `\ ` to `' '` into `dst` without allocating when `dst` has spare capacity.
fn decode_escaped_spaces_into(raw: &str, dst: &mut String) {
    let bytes = raw.as_bytes();
    let n = bytes.len();
    let mut seg = 0usize;
    let mut i = 0usize;
    while i + 1 < n {
        if bytes[i] == b'\\' && bytes[i + 1] == b' ' {
            if i > seg {
                dst.push_str(&raw[seg..i]);
            }
            dst.push(' ');
            i += 2;
            seg = i;
        } else {
            i += 1;
        }
    }
    if seg < n {
        dst.push_str(&raw[seg..n]);
    }
}

#[inline]
fn edge_trim_of(kind: TermKind, needle: &str) -> EdgeTrim {
    if needle.is_empty() {
        return EdgeTrim::Keep;
    }
    let left = matches!(kind, TermKind::Prefix | TermKind::Whole)
        && !needle.chars().next().is_some_and(char::is_whitespace);
    let right = matches!(kind, TermKind::Suffix | TermKind::Whole)
        && !needle.chars().next_back().is_some_and(char::is_whitespace);
    match (left, right) {
        (true, true) => EdgeTrim::Both,
        (true, false) => EdgeTrim::Left,
        (false, true) => EdgeTrim::Right,
        (false, false) => EdgeTrim::Keep,
    }
}

#[inline]
fn trim_edges(s: &str, trim: EdgeTrim) -> &str {
    match trim {
        EdgeTrim::Keep => s,
        EdgeTrim::Left => s.trim_start(),
        EdgeTrim::Right => s.trim_end(),
        EdgeTrim::Both => s.trim(),
    }
}

/// True when `[start, end)` sits on `fzf` word boundaries on both edges: edge of string or
/// adjacent character outside Unicode Letter | Number (so `_`, punctuation, whitespace are
/// boundaries).
#[inline]
fn is_fzf_boundary_span(hay: &str, start: usize, end: usize) -> bool {
    if start > 0 {
        let prev_alnum = if hay.is_ascii() {
            hay.as_bytes()[start - 1].is_ascii_alphanumeric()
        } else {
            hay[..start]
                .chars()
                .next_back()
                .is_some_and(char::is_alphanumeric)
        };
        if prev_alnum {
            return false;
        }
    }
    if end < hay.len() {
        let next_alnum = if hay.is_ascii() {
            hay.as_bytes()[end].is_ascii_alphanumeric()
        } else {
            hay[end..].chars().next().is_some_and(char::is_alphanumeric)
        };
        if next_alnum {
            return false;
        }
    }
    true
}

/// True when `start` begins a Stage word boundary (index 0 or preceded by a separator).
#[inline]
fn is_start_word_boundary(hay: &str, start: usize) -> bool {
    if start == 0 {
        return true;
    }
    if hay.is_ascii() {
        is_word_separator(hay.as_bytes()[start - 1] as char)
    } else {
        hay[..start]
            .chars()
            .next_back()
            .is_none_or(is_word_separator)
    }
}

/// Zero-allocation whole-string equality check (folded when `fold`), returning case-mismatch count.
#[inline]
pub(super) fn eq_match(needle: &str, hay: &str, fold: bool) -> Option<usize> {
    if needle.is_ascii() && hay.is_ascii() {
        let nb = needle.as_bytes();
        let hb = hay.as_bytes();
        if nb.len() != hb.len() {
            return None;
        }
        if !fold {
            return (nb == hb).then_some(0);
        }
        let mut mismatches = 0usize;
        for (&a, &b) in nb.iter().zip(hb.iter()) {
            if a != b {
                if !a.eq_ignore_ascii_case(&b) {
                    return None;
                }
                mismatches += 1;
            }
        }
        return Some(mismatches);
    }

    let mut ni = needle.chars();
    let mut hi = hay.chars();
    let mut mismatches = 0usize;
    loop {
        match (ni.next(), hi.next()) {
            (None, None) => return Some(mismatches),
            (Some(a), Some(b)) => {
                if a != b {
                    if !fold || fold_char(a) != fold_char(b) {
                        return None;
                    }
                    mismatches += 1;
                }
            }
            _ => return None,
        }
    }
}

/// Zero-allocation prefix match, returning `(matched_end_byte, case_mismatches)`.
#[inline]
pub(super) fn prefix_match(needle: &str, hay: &str, fold: bool) -> Option<(usize, usize)> {
    if needle.is_ascii() && hay.is_ascii() {
        let nb = needle.as_bytes();
        let hb = hay.as_bytes();
        if nb.len() > hb.len() {
            return None;
        }
        if !fold {
            return hb.starts_with(nb).then_some((nb.len(), 0));
        }
        let mut mismatches = 0usize;
        for (&a, &b) in nb.iter().zip(hb.iter()) {
            if a != b {
                if !a.eq_ignore_ascii_case(&b) {
                    return None;
                }
                mismatches += 1;
            }
        }
        return Some((nb.len(), mismatches));
    }

    let mut hi = hay.char_indices();
    let mut end_byte = 0usize;
    let mut mismatches = 0usize;
    for a in needle.chars() {
        let (idx, b) = hi.next()?;
        if a != b {
            if !fold || fold_char(a) != fold_char(b) {
                return None;
            }
            mismatches += 1;
        }
        end_byte = idx + b.len_utf8();
    }
    Some((end_byte, mismatches))
}

/// Zero-allocation suffix match, returning `(matched_start_byte, case_mismatches)`.
#[inline]
pub(super) fn suffix_match(needle: &str, hay: &str, fold: bool) -> Option<(usize, usize)> {
    if needle.is_ascii() && hay.is_ascii() {
        let nb = needle.as_bytes();
        let hb = hay.as_bytes();
        if nb.len() > hb.len() {
            return None;
        }
        let start = hb.len() - nb.len();
        if !fold {
            return (hb[start..] == *nb).then_some((start, 0));
        }
        let mut mismatches = 0usize;
        for (&a, &b) in nb.iter().zip(&hb[start..]) {
            if a != b {
                if !a.eq_ignore_ascii_case(&b) {
                    return None;
                }
                mismatches += 1;
            }
        }
        return Some((start, mismatches));
    }

    let mut hi = hay.char_indices().rev();
    let mut start_byte = hay.len();
    let mut mismatches = 0usize;
    for a in needle.chars().rev() {
        let (idx, b) = hi.next()?;
        if a != b {
            if !fold || fold_char(a) != fold_char(b) {
                return None;
            }
            mismatches += 1;
        }
        start_byte = idx;
    }
    Some((start_byte, mismatches))
}

/// Zero-allocation contiguous substring search (ASCII fast path + Unicode fallback).
///
/// Returns `(start_byte, end_byte, case_mismatches, at_start_word_boundary)`:
/// - When `require_both_boundaries` is `true`, only accepts `fzf` word-boundary spans (`'foo'`).
/// - When `prefer_start_boundary` is `true`, continues scanning after an interior hit to return
///   the earliest start-word-boundary hit if one exists (matching Stage's tier preference).
pub(super) fn find_substring(
    needle: &str,
    hay: &str,
    fold: bool,
    require_both_boundaries: bool,
    prefer_start_boundary: bool,
) -> Option<(usize, usize, usize, bool)> {
    if needle.is_empty() {
        return Some((0, 0, 0, true));
    }
    if hay.is_empty() {
        return None;
    }

    if needle.is_ascii() && hay.is_ascii() {
        let nb = needle.as_bytes();
        let hb = hay.as_bytes();
        let n = nb.len();
        let h = hb.len();
        if n > h {
            return None;
        }
        let n0 = nb[0];
        let n0_lo = n0.to_ascii_lowercase();
        let mut fallback: Option<(usize, usize, usize, bool)> = None;

        for pos in 0..=(h - n) {
            let b0 = hb[pos];
            if fold {
                if b0.to_ascii_lowercase() != n0_lo {
                    continue;
                }
            } else if b0 != n0 {
                continue;
            }
            let mut ok = true;
            let mut mm = usize::from(fold && b0 != n0);
            for k in 1..n {
                let a = nb[k];
                let b = hb[pos + k];
                if a != b {
                    if !fold || !a.eq_ignore_ascii_case(&b) {
                        ok = false;
                        break;
                    }
                    mm += 1;
                }
            }
            if !ok {
                continue;
            }
            let end = pos + n;
            if require_both_boundaries && !is_fzf_boundary_span(hay, pos, end) {
                continue;
            }
            let at_start_bon = is_start_word_boundary(hay, pos);
            if at_start_bon || !prefer_start_boundary || require_both_boundaries {
                return Some((pos, end, mm, at_start_bon));
            }
            if fallback.is_none() {
                fallback = Some((pos, end, mm, false));
            }
        }
        return fallback;
    }

    let mut fallback: Option<(usize, usize, usize, bool)> = None;
    for (pos, _) in hay.char_indices() {
        let Some((rel_end, mm)) = prefix_match(needle, &hay[pos..], fold) else {
            continue;
        };
        let end = pos + rel_end;
        if require_both_boundaries && !is_fzf_boundary_span(hay, pos, end) {
            continue;
        }
        let at_start_bon = is_start_word_boundary(hay, pos);
        if at_start_bon || !prefer_start_boundary || require_both_boundaries {
            return Some((pos, end, mm, at_start_bon));
        }
        if fallback.is_none() {
            fallback = Some((pos, end, mm, false));
        }
    }
    fallback
}

/// True when `word` appears at a word boundary inside `haystack` (start of string or preceded by
/// a non-alphanumeric character), folded when `fold` is `true` — zero heap allocations.
pub(super) fn matches_word_boundary_folded(haystack: &str, word: &str, fold: bool) -> bool {
    if word.is_empty() {
        return true;
    }
    if word.is_ascii() && haystack.is_ascii() {
        let wb = word.as_bytes();
        let hb = haystack.as_bytes();
        if wb.len() > hb.len() {
            return false;
        }
        for pos in 0..=(hb.len() - wb.len()) {
            let boundary = pos == 0 || !hb[pos - 1].is_ascii_alphanumeric();
            if !boundary {
                continue;
            }
            let matched = if fold {
                wb.iter()
                    .zip(&hb[pos..pos + wb.len()])
                    .all(|(a, b)| a.eq_ignore_ascii_case(b))
            } else {
                &hb[pos..pos + wb.len()] == wb
            };
            if matched {
                return true;
            }
        }
        return false;
    }

    for (pos, _) in haystack.char_indices() {
        let boundary = pos == 0
            || haystack[..pos]
                .chars()
                .next_back()
                .is_none_or(|c| !c.is_alphanumeric());
        if boundary && prefix_match(word, &haystack[pos..], fold).is_some() {
            return true;
        }
    }
    false
}
