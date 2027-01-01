//! Zero-allocation two-state Gotoh / Smith-Waterman fuzzy matcher, `fzf` extended query parser &
//! evaluator, and multi-tier Stage Command Palette & Settings search scorer.
//!
//! Adapted from `anomalyco/blood` (`pkg/fuzzy/`, MIT License).
//!
//! # Architecture
//! - `gotoh`: Two-state Gotoh / Smith-Waterman DP (`M` match row + `D` affine-gap state) with
//!   word-boundary, camelCase, path-separator, first-character, and consecutive bonuses, a
//!   zero-decode ASCII fast path, full Unicode simple case folding, forward/backward prefilter
//!   span tightening, and a bounded two-start greedy fallback past [`MAX_DP_NEEDLE`] /
//!   [`MAX_DP_HAYSTACK`].
//! - `query`: Full `fzf` extended query syntax (whitespace AND terms, `|` OR term-sets,
//!   `'exact`, `'boundary'`, `^prefix`, `suffix$`, `^whole$`, `!inverse-exact`, `!'inverse-fuzzy`,
//!   `!^inverse-prefix`, `!suffix$`, `\ ` escaped spaces, and standalone `\|`).
//! - [`FuzzyScratch`]: Reusable DP + Unicode decode + parsed-query workspace. Once warmed up to
//!   the maximum candidate window width, repeated scoring sweeps perform **zero heap allocations**.

mod gotoh;
mod query;
#[cfg(test)]
mod tests;

pub use gotoh::{
    resolve_case_fold, CaseFold, CaseMode, MatchResult, ANCHOR_BONUS, BONUS_CAMEL,
    BONUS_CONSECUTIVE, BONUS_DELIM, BONUS_FIRST, BONUS_PATH, MAX_DP_HAYSTACK, MAX_DP_NEEDLE,
    PENALTY_CASE, PENALTY_GAP_EXT, PENALTY_GAP_START, SCORE_MATCH,
};
pub use query::{
    parse_query, CatalogMatchTier, CatalogScore, ParsedQuery, QueryMode, QueryTerm, TermKind,
};

use gotoh::DpBufs;
use query::QueryBufs;

/// Matching strictness for one candidate field in [`score_search_fields`] and
/// [`FuzzyScratch::score_fields`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MatchMode {
    /// Full structured fuzzy match (exact > prefix > word-boundary > substring > Gotoh DP).
    Fuzzy,
    /// Contiguous match only (exact > prefix > word-boundary > substring); used for prose
    /// descriptions so unrelated queries cannot match scattered characters across a sentence.
    Substring,
    /// Prefix-only match for tokens of length >= 3; used for category tags (`colors`, `keybinds`,
    /// `geometry`, `behavior`) to prevent false-positive category dumps.
    CategoryPrefix,
}

/// Reusable scratch workspace for zero-allocation fuzzy alignment and `fzf` query scoring.
///
/// Pass `&mut FuzzyScratch` across a candidate loop (or hold it inside a picker) to eliminate
/// per-candidate DP, Unicode decode, and query-parsing heap allocations.
#[derive(Clone, Debug, Default)]
pub struct FuzzyScratch {
    dp: DpBufs,
    query: QueryBufs,
}

impl FuzzyScratch {
    /// Create an empty scratch workspace (grows lazily on first use, then reuses buffers).
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Create a scratch workspace pre-sized for candidate windows up to `window_cap` bytes/chars
    /// (clamped to `64..=MAX_DP_HAYSTACK`).
    #[must_use]
    pub fn with_capacity(window_cap: usize) -> Self {
        Self {
            dp: DpBufs::with_capacity(window_cap),
            query: QueryBufs::with_capacity(128),
        }
    }

    /// Compute the optimal two-state Gotoh / Smith-Waterman alignment score of `needle` in `hay`
    /// without allocating once warm. Returns `None` when `needle` is not a subsequence of `hay`.
    #[must_use]
    pub fn score(&mut self, needle: &str, hay: &str, mode: CaseMode) -> Option<i32> {
        let fold = resolve_case_fold(mode, needle);
        self.dp.score(needle, hay, fold, None)
    }

    /// Compute the optimal two-state Gotoh score and write strictly increasing matched UTF-8 byte
    /// offsets into `out_positions` (cleared on hit, untouched on `None`). Zero allocations once
    /// both `self` and `out_positions` are warm.
    #[must_use]
    pub fn match_indices_into(
        &mut self,
        needle: &str,
        hay: &str,
        mode: CaseMode,
        out_positions: &mut Vec<usize>,
    ) -> Option<i32> {
        let fold = resolve_case_fold(mode, needle);
        self.dp.score(needle, hay, fold, Some(out_positions))
    }

    /// Compute the optimal two-state Gotoh score and return owned matched byte positions.
    #[must_use]
    pub fn match_indices(
        &mut self,
        needle: &str,
        hay: &str,
        mode: CaseMode,
    ) -> Option<MatchResult> {
        let mut positions = Vec::with_capacity(needle.len());
        let score = self.match_indices_into(needle, hay, mode, &mut positions)?;
        Some(MatchResult { score, positions })
    }

    /// Fast zero-allocation subsequence check (ASCII fast path + Unicode simple case folding).
    #[must_use]
    pub fn is_subsequence(needle: &str, hay: &str, mode: CaseMode) -> bool {
        let fold = resolve_case_fold(mode, needle);
        gotoh::is_subsequence(needle, hay, fold)
    }

    /// Parse `query` once into internal reusable buffers so subsequent [`Self::score_prepared_line`],
    /// [`Self::score_prepared_fields`], and [`Self::score_prepared_catalog`] calls skip re-parsing
    /// and perform zero heap allocations across the candidate sweep.
    pub fn prepare_query(&mut self, query: &str, query_mode: QueryMode, case_mode: CaseMode) {
        self.query.prepare(query, query_mode, case_mode);
    }

    /// Whether the most recently prepared query uses extended `fzf` syntax (`'`, `^`, `$`, `!`,
    /// `|`, `\ `) or `QueryMode::Exact`.
    #[must_use]
    pub fn has_extended_syntax(&self) -> bool {
        self.query.has_extended_syntax()
    }

    /// Score a single candidate string against the previously prepared query (zero allocs warm).
    #[must_use]
    pub fn score_prepared_line(&mut self, hay: &str) -> Option<i32> {
        self.query.score_line(hay, &mut self.dp)
    }

    /// Parse (reusing scratch) and score a single candidate string against an `fzf` extended query.
    #[must_use]
    pub fn score_query(
        &mut self,
        query: &str,
        hay: &str,
        query_mode: QueryMode,
        case_mode: CaseMode,
    ) -> Option<i32> {
        self.prepare_query(query, query_mode, case_mode);
        self.score_prepared_line(hay)
    }

    /// Score weighted multi-field candidates against the previously prepared query (zero allocs warm).
    ///
    /// Negated terms (`!term`) reject the candidate if **any** field matches; OR clauses (`a | b`)
    /// accept if either branch matches.
    #[must_use]
    pub fn score_prepared_fields(&mut self, fields: &[(&str, i32, MatchMode)]) -> Option<i32> {
        self.query.score_fields(fields, &mut self.dp)
    }

    /// Parse (reusing scratch) and score weighted multi-field candidates using case-insensitive
    /// `fzf` extended query syntax (Stage Settings default).
    #[must_use]
    pub fn score_fields(&mut self, query: &str, fields: &[(&str, i32, MatchMode)]) -> Option<i32> {
        self.score_fields_with_case(query, fields, QueryMode::Fuzzy, CaseMode::Insensitive)
    }

    /// Parse (reusing scratch) and score weighted multi-field candidates with explicit
    /// [`QueryMode`] and [`CaseMode`].
    #[must_use]
    pub fn score_fields_with_case(
        &mut self,
        query: &str,
        fields: &[(&str, i32, MatchMode)],
        query_mode: QueryMode,
        case_mode: CaseMode,
    ) -> Option<i32> {
        self.prepare_query(query, query_mode, case_mode);
        self.score_prepared_fields(fields)
    }

    /// Score one Stage Command Palette catalog item against the previously prepared query,
    /// returning both its score and [`CatalogMatchTier`] (zero heap allocations when warm).
    #[must_use]
    pub fn score_prepared_catalog_detailed(
        &mut self,
        label: &str,
        category_label: &str,
        extra_blob: Option<&str>,
    ) -> Option<CatalogScore> {
        self.query
            .score_catalog_detailed(label, category_label, extra_blob, &mut self.dp)
    }

    /// Score one Stage Command Palette catalog item against the previously prepared query
    /// (zero heap allocations when warm).
    #[must_use]
    pub fn score_prepared_catalog(
        &mut self,
        label: &str,
        category_label: &str,
        extra_blob: Option<&str>,
    ) -> Option<i32> {
        self.query
            .score_catalog(label, category_label, extra_blob, &mut self.dp)
    }

    /// Parse (reusing scratch) and score one Stage Command Palette catalog item using
    /// case-insensitive `fzf` extended syntax (zero heap allocations when warm).
    #[must_use]
    pub fn score_catalog_entry(
        &mut self,
        query: &str,
        label: &str,
        category_label: &str,
        extra_blob: Option<&str>,
    ) -> Option<i32> {
        self.prepare_query(query, QueryMode::Fuzzy, CaseMode::Insensitive);
        self.score_prepared_catalog(label, category_label, extra_blob)
    }
}

/// Multi-term case-insensitive `fzf` + Gotoh scorer across weighted candidate fields with
/// per-field [`MatchMode`], reusing `scratch`.
#[must_use]
pub fn score_search_fields_with(
    query: &str,
    fields: &[(&str, i32, MatchMode)],
    scratch: &mut FuzzyScratch,
) -> Option<i32> {
    scratch.score_fields(query, fields)
}

/// One-shot convenience wrapper around [`score_search_fields_with`]. Prefer passing a reused
/// [`FuzzyScratch`] inside candidate loops.
#[must_use]
pub fn score_search_fields(query: &str, fields: &[(&str, i32, MatchMode)]) -> Option<i32> {
    let mut scratch = FuzzyScratch::new();
    scratch.score_fields(query, fields)
}

/// Stage Command Palette catalog scorer reusing `scratch`.
#[must_use]
pub fn score_catalog_entry_with(
    query: &str,
    label: &str,
    category_label: &str,
    extra_blob: Option<&str>,
    scratch: &mut FuzzyScratch,
) -> Option<i32> {
    scratch.score_catalog_entry(query, label, category_label, extra_blob)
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
