//! Pure-Rust, zero-dependency `.gitignore` / `.ignore` / `.git/info/exclude`
//! glob and scoped directory rule engine.
//!
//! Adapted from `anomalyco/blood` (`pkg/walk/`, MIT License): forward-only
//! linear-time segment and globstar matching (single remembered `*` / `**`,
//! zero recursion, zero exponential backtracking), full `gitignore(5)` line
//! parsing, character classes (including `[!...]`, `[^...]`, and POSIX
//! `[:class:]`), and lock-free `Arc`-linked per-directory rule scopes for
//! parallel Rayon traversal.

use std::io::Read;
use std::path::{Path, PathBuf};
use std::sync::Arc;

/// Upper bound on reading a single `.gitignore` / `.ignore` / `info/exclude` file.
const MAX_IGNORE_FILE_BYTES: u64 = 4 * 1024 * 1024;

/// Upper bound on reading a `.git` pointer or `commondir` file.
const MAX_GIT_POINTER_BYTES: u64 = 64 * 1024;

/// Precedence tier for ignore rule sources.
///
/// Higher tiers override lower tiers even when defined in an ancestor directory
/// (`.git/info/exclude` < `.gitignore` < `.ignore`), and within the same tier
/// deeper directories and later lines win.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
#[repr(u8)]
pub enum IgnoreTier {
    /// `<repo>/.git/info/exclude` (or linked-worktree `commondir/info/exclude`).
    Exclude = 0,
    /// Per-directory `.gitignore`.
    Gitignore = 1,
    /// Per-directory `.ignore` (highest precedence, matching ripgrep).
    Ignore = 2,
}

impl IgnoreTier {
    #[inline]
    fn from_u8(v: u8) -> Self {
        match v {
            0 => Self::Exclude,
            1 => Self::Gitignore,
            _ => Self::Ignore,
        }
    }
}

/// Outcome of testing one `[...]` character class against a single byte.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ClassStep {
    /// No closing `]` in the segment: treat the opening `[` as a literal byte.
    Literal,
    /// Valid class matched; resume pattern matching at `next` (just past `]`).
    Matched { next: usize },
    /// Valid class did not match (or contained an inverted range like `[z-a]`).
    NoMatch,
}

/// Whether `slice` ends with an odd number of consecutive `\` bytes.
#[inline]
fn has_odd_trailing_backslashes(slice: &[u8]) -> bool {
    let mut count = 0usize;
    let mut i = slice.len();
    while i > 0 && slice[i - 1] == b'\\' {
        count += 1;
        i -= 1;
    }
    (count & 1) == 1
}

/// Tests C-locale POSIX character class membership (`[:alpha:]`, `[:digit:]`, etc.).
#[inline]
fn matches_posix_class(name: &[u8], tb: u8) -> bool {
    match name {
        b"alnum" => tb.is_ascii_alphanumeric(),
        b"alpha" => tb.is_ascii_alphabetic(),
        b"ascii" => tb.is_ascii(),
        b"blank" => tb == b' ' || tb == b'\t',
        b"cntrl" => tb.is_ascii_control(),
        b"digit" => tb.is_ascii_digit(),
        b"graph" => tb.is_ascii_graphic(),
        b"lower" => tb.is_ascii_lowercase(),
        b"print" => tb.is_ascii_graphic() || tb == b' ',
        b"punct" => tb.is_ascii_punctuation(),
        b"space" => matches!(tb, b' ' | b'\t' | b'\n' | b'\r' | 0x0B | 0x0C),
        b"upper" => tb.is_ascii_uppercase(),
        b"word" => tb.is_ascii_alphanumeric() || tb == b'_',
        b"xdigit" => tb.is_ascii_hexdigit(),
        _ => false,
    }
}

/// Finds the end of a `[:name:]` token starting after `[:` (`from`), returning
/// `(name_lo, name_hi, next)` where `next` is just past `:]`.
fn posix_class_span(pat: &[u8], from: usize, pe: usize) -> Option<(usize, usize, usize)> {
    let mut j = from;
    while j + 1 < pe {
        if pat[j] == b':' && pat[j + 1] == b']' {
            return Some((from, j, j + 2));
        }
        if pat[j] == b']' {
            return None;
        }
        j += 1;
    }
    None
}

/// Returns the byte offset just past the closing `]` of a `[...]` class starting
/// at `open`, or `open + 1` if unclosed inside `s[open..end]`.
fn skip_class(s: &[u8], open: usize, end: usize) -> usize {
    let mut i = open + 1;
    if i >= end {
        return open + 1;
    }
    if s[i] == b'!' || s[i] == b'^' {
        i += 1;
    }
    let mut first = true;
    while i < end {
        if s[i] == b'[' && i + 1 < end && s[i + 1] == b':' {
            if let Some((_, _, next)) = posix_class_span(s, i + 2, end) {
                i = next;
                first = false;
                continue;
            }
        }
        let b = s[i];
        if !first && b == b']' {
            return i + 1;
        }
        first = false;
        i = if b == b'\\' && i + 1 < end {
            i + 2
        } else {
            i + 1
        };
        if i + 1 < end && s[i] == b'-' && s[i + 1] != b']' {
            i += 1;
            i = if s[i] == b'\\' && i + 1 < end {
                i + 2
            } else {
                i + 1
            };
        }
    }
    open + 1
}

/// Tests one `[...]` character class starting at `open` against byte `tb`.
fn match_class(pat: &[u8], open: usize, pe: usize, tb: u8) -> ClassStep {
    let mut i = open + 1;
    if i >= pe {
        return ClassStep::Literal;
    }
    let negate = pat[i] == b'!' || pat[i] == b'^';
    if negate {
        i += 1;
    }
    if i >= pe {
        return ClassStep::Literal;
    }
    let mut first = true;
    let mut found = false;
    let mut bad_range = false;
    while i < pe {
        if !first && pat[i] == b']' {
            if bad_range {
                return ClassStep::NoMatch;
            }
            let ok = tb != b'/' && if negate { !found } else { found };
            return if ok {
                ClassStep::Matched { next: i + 1 }
            } else {
                ClassStep::NoMatch
            };
        }
        first = false;
        if pat[i] == b'[' && i + 1 < pe && pat[i + 1] == b':' {
            if let Some((nlo, nhi, next)) = posix_class_span(pat, i + 2, pe) {
                if !found && matches_posix_class(&pat[nlo..nhi], tb) {
                    found = true;
                }
                i = next;
                continue;
            }
        }
        let lo = if pat[i] == b'\\' && i + 1 < pe {
            let v = pat[i + 1];
            i += 2;
            v
        } else {
            let v = pat[i];
            i += 1;
            v
        };
        if i + 1 < pe && pat[i] == b'-' && pat[i + 1] != b']' {
            i += 1;
            let hi = if pat[i] == b'\\' && i + 1 < pe {
                let v = pat[i + 1];
                i += 2;
                v
            } else {
                let v = pat[i];
                i += 1;
                v
            };
            if lo > hi {
                bad_range = true;
            } else if tb >= lo && tb <= hi {
                found = true;
            }
        } else if tb == lo {
            found = true;
        }
    }
    ClassStep::Literal
}

/// Byte offset where the pattern segment holding `from` ends (`/` outside closed `[...]`).
fn pat_seg_end(pat: &[u8], from: usize) -> usize {
    let mut i = from;
    let n = pat.len();
    while i < n {
        let b = pat[i];
        if b == b'/' {
            return i;
        }
        if b == b'[' {
            i = skip_class(pat, i, n);
            continue;
        }
        if b == b'\\' && i + 1 < n && pat[i + 1] != b'/' {
            i += 2;
            continue;
        }
        i += 1;
    }
    n
}

/// Byte offset where the text path segment holding `from` ends (`/` or `s.len()`).
#[inline]
fn seg_end(s: &[u8], from: usize) -> usize {
    s[from..]
        .iter()
        .position(|&b| b == b'/')
        .map_or(s.len(), |off| from + off)
}

/// Forward-only single-segment glob matcher (no `/`): `*` any run, `?` one byte,
/// `[...]` character classes, `\` escapes. Remembers at most one `*`, so matching
/// is strictly O(|pat| * |text|) with zero recursion and zero heap allocation.
fn seg_match(pat: &[u8], text: &[u8]) -> bool {
    let pn = pat.len();
    let tn = text.len();
    let mut p = 0usize;
    let mut t = 0usize;
    let mut star_next = pn + 1;
    let mut at = 0usize;
    loop {
        if p < pn && pat[p] == b'*' {
            p += 1;
            while p < pn && pat[p] == b'*' {
                p += 1;
            }
            if p >= pn {
                return true;
            }
            star_next = p;
            at = t;
            let next_c = pat[p];
            if !matches!(next_c, b'?' | b'[' | b'\\') {
                if let Some(off) = text[t..].iter().position(|&b| b == next_c) {
                    t += off;
                    at = t;
                    p += 1;
                    t += 1;
                } else {
                    return false;
                }
            }
            continue;
        }
        if p < pn && t < tn {
            let c = pat[p];
            let tb = text[t];
            if c == b'?' {
                p += 1;
                t += 1;
                continue;
            }
            if c == b'\\' {
                if p + 1 >= pn {
                    return false;
                }
                if tb == pat[p + 1] {
                    p += 2;
                    t += 1;
                    continue;
                }
            } else if c == b'[' {
                match match_class(pat, p, pn, tb) {
                    ClassStep::Matched { next } => {
                        p = next;
                        t += 1;
                        continue;
                    }
                    ClassStep::Literal => {
                        if tb == b'[' {
                            p += 1;
                            t += 1;
                            continue;
                        }
                    }
                    ClassStep::NoMatch => {}
                }
            } else if tb == c {
                p += 1;
                t += 1;
                continue;
            }
        }
        if p >= pn && t >= tn {
            return true;
        }
        if star_next > pn || at >= tn {
            return false;
        }
        at += 1;
        p = star_next;
        let sc = pat[p];
        if !matches!(sc, b'?' | b'[' | b'\\') {
            if let Some(off) = text[at..].iter().position(|&b| b == sc) {
                at += off;
                t = at + 1;
                p += 1;
            } else {
                return false;
            }
        } else {
            t = at;
        }
    }
}

/// Forward-only multi-segment path glob matcher: `*`, `?`, `[...]` stay within
/// one `/`-separated segment; a whole-segment `**` spans zero or more segments.
fn path_glob_match(pat: &[u8], text: &[u8]) -> bool {
    let pn = pat.len();
    let tn = text.len();
    let mut ps = 0usize;
    let mut ts = 0usize;
    let mut star_pat = pn + 1;
    let mut star_text = 0usize;
    loop {
        if ps >= pn {
            if ts >= tn {
                return true;
            }
        } else {
            let pe = pat_seg_end(pat, ps);
            let te = seg_end(text, ts);
            let seg_pe = if pe < pn && has_odd_trailing_backslashes(&pat[ps..pe]) {
                pe - 1
            } else {
                pe
            };
            let is_globstar = pe - ps == 2 && pat[ps] == b'*' && pat[ps + 1] == b'*';
            if is_globstar {
                if pe >= pn {
                    return true;
                }
                star_pat = pe + 1;
                star_text = ts;
                ps = star_pat;
                continue;
            }
            if (pe >= pn) == (te >= tn) && seg_match(&pat[ps..seg_pe], &text[ts..te]) {
                if pe >= pn && te >= tn {
                    return true;
                }
                if pe < pn && te < tn {
                    ps = pe + 1;
                    ts = te + 1;
                    continue;
                }
            }
        }
        if star_pat > pn {
            return false;
        }
        let se = seg_end(text, star_text);
        if se >= tn {
            return false;
        }
        star_text = se + 1;
        ps = star_pat;
        ts = star_text;
    }
}

/// Match a gitignore-style glob `pattern` against a `/`-separated relative path `text`.
///
/// Supports `*` (single segment), `?` (single byte, not `/`), character classes
/// `[a-z]` / `[!a-z]` / `[^a-z]` / POSIX `[:class:]`, whole-segment `**` (`**/foo`,
/// `foo/**`, `a/**/b`), and `\` escapes. Runs in forward-only O(|pattern| * |text|)
/// time with zero heap allocations.
pub fn glob_match(pattern: &str, text: &str) -> bool {
    path_glob_match(pattern.as_bytes(), text.as_bytes())
}

/// Whether `bytes` contains any glob metacharacter or escape.
#[inline]
fn has_glob_meta(bytes: &[u8]) -> bool {
    bytes
        .iter()
        .any(|&b| matches!(b, b'*' | b'?' | b'[' | b'\\'))
}

#[derive(Clone, Debug)]
enum RuleMatcher {
    /// Matches every entry under the rule's base directory (`*`, `**`).
    Always,
    /// Unanchored literal leaf name (`target`, `.DS_Store`, `s3-out`).
    LeafExact(String),
    /// Unanchored literal leaf suffix (`*.pyc`, `*.json.gz`).
    LeafSuffix(String),
    /// Unanchored literal leaf prefix (`tmp*`).
    LeafPrefix(String),
    /// Unanchored single-segment glob (`[a-z]*.tmp`, `\#foo`, `foo?bar`).
    LeafGlob {
        pat: String,
        first_lit: Option<u8>,
        last_lit: Option<u8>,
    },
    /// Anchored exact relative path (`launch_config.toml`, `native/launch_config.toml`).
    PathExact(String),
    /// Anchored literal directory prefix + `/**` (`out/tooling-ab/**`).
    PathPrefix(String),
    /// Anchored general path glob (`out/*.png`, `a/**/b`, `**/foo/bar`).
    PathGlob {
        pat: String,
        first_lit: Option<u8>,
        last_lit: Option<u8>,
    },
}

#[inline]
fn glob_first_lit(bytes: &[u8]) -> Option<u8> {
    let &fb = bytes.first()?;
    if matches!(fb, b'*' | b'?' | b'[' | b'\\' | b'/') {
        None
    } else {
        Some(fb)
    }
}

#[inline]
fn glob_last_lit(bytes: &[u8]) -> Option<u8> {
    let &lb = bytes.last()?;
    if matches!(lb, b'*' | b'?' | b']' | b'\\' | b'/') {
        None
    } else {
        Some(lb)
    }
}

impl RuleMatcher {
    fn classify(pat: &str, anchored: bool) -> Self {
        let bytes = pat.as_bytes();
        if !anchored {
            if bytes.iter().all(|&b| b == b'*') {
                return Self::Always;
            }
            if !has_glob_meta(bytes) {
                return Self::LeafExact(pat.to_owned());
            }
            if bytes[0] == b'*' {
                let rest = pat.trim_start_matches('*');
                if !rest.is_empty() && !has_glob_meta(rest.as_bytes()) {
                    return Self::LeafSuffix(rest.to_owned());
                }
            }
            if bytes[bytes.len() - 1] == b'*' {
                let rest = pat.trim_end_matches('*');
                if !rest.is_empty() && !has_glob_meta(rest.as_bytes()) {
                    return Self::LeafPrefix(rest.to_owned());
                }
            }
            return Self::LeafGlob {
                pat: pat.to_owned(),
                first_lit: glob_first_lit(bytes),
                last_lit: glob_last_lit(bytes),
            };
        }

        if pat == "**" {
            return Self::Always;
        }
        if !has_glob_meta(bytes) {
            return Self::PathExact(pat.to_owned());
        }
        if let Some(pre) = pat.strip_suffix("/**") {
            if !pre.is_empty() && !has_glob_meta(pre.as_bytes()) {
                return Self::PathPrefix(pre.to_owned());
            }
        }
        Self::PathGlob {
            pat: pat.to_owned(),
            first_lit: glob_first_lit(bytes),
            last_lit: glob_last_lit(bytes),
        }
    }

    #[inline]
    fn matches(
        &self,
        parent_sub: &str,
        name: &str,
        scratch: &mut String,
        joined_ready: &mut bool,
    ) -> bool {
        match self {
            Self::Always => true,
            Self::LeafExact(lit) => name == lit,
            Self::LeafSuffix(suf) => name.ends_with(suf.as_str()),
            Self::LeafPrefix(pre) => name.starts_with(pre.as_str()),
            Self::LeafGlob {
                pat,
                first_lit,
                last_lit,
            } => {
                let nb = name.as_bytes();
                if let Some(fb) = *first_lit {
                    if nb.first() != Some(&fb) {
                        return false;
                    }
                }
                if let Some(lb) = *last_lit {
                    if nb.last() != Some(&lb) {
                        return false;
                    }
                }
                seg_match(pat.as_bytes(), nb)
            }
            Self::PathExact(lit) => {
                if parent_sub.is_empty() {
                    name == lit
                } else {
                    lit.len() == parent_sub.len() + 1 + name.len()
                        && lit.as_bytes()[parent_sub.len()] == b'/'
                        && lit.starts_with(parent_sub)
                        && lit.ends_with(name)
                }
            }
            Self::PathPrefix(pre) => {
                parent_sub == pre
                    || (parent_sub.len() > pre.len()
                        && parent_sub.as_bytes()[pre.len()] == b'/'
                        && parent_sub.starts_with(pre.as_str()))
            }
            Self::PathGlob {
                pat,
                first_lit,
                last_lit,
            } => {
                if let Some(fb) = *first_lit {
                    let first = if parent_sub.is_empty() {
                        name.as_bytes().first()
                    } else {
                        parent_sub.as_bytes().first()
                    };
                    if first != Some(&fb) {
                        return false;
                    }
                }
                if let Some(lb) = *last_lit {
                    if name.as_bytes().last() != Some(&lb) {
                        return false;
                    }
                }
                if parent_sub.is_empty() {
                    path_glob_match(pat.as_bytes(), name.as_bytes())
                } else {
                    if !*joined_ready {
                        scratch.clear();
                        scratch.reserve(parent_sub.len() + 1 + name.len());
                        scratch.push_str(parent_sub);
                        scratch.push('/');
                        scratch.push_str(name);
                        *joined_ready = true;
                    }
                    path_glob_match(pat.as_bytes(), scratch.as_bytes())
                }
            }
        }
    }
}

#[derive(Clone, Debug)]
struct CompiledRule {
    matcher: RuleMatcher,
    negated: bool,
    dir_only: bool,
}

/// Parses one line of a `.gitignore` / `.ignore` / `info/exclude` file per `gitignore(5)`.
fn parse_rule(raw_line: &str) -> Option<CompiledRule> {
    let bytes = raw_line.as_bytes();
    let mut end = bytes.len();
    if end > 0 && bytes[end - 1] == b'\r' {
        end -= 1;
    }
    while end > 0 && bytes[end - 1] == b' ' {
        if has_odd_trailing_backslashes(&bytes[..end - 1]) {
            break;
        }
        end -= 1;
    }
    if end == 0 || bytes[0] == b'#' {
        return None;
    }

    let mut lo = 0usize;
    let negated = bytes[lo] == b'!';
    if negated {
        lo += 1;
    }
    let mut dir_only = false;
    if end > lo && bytes[end - 1] == b'/' && !has_odd_trailing_backslashes(&bytes[lo..end - 1]) {
        dir_only = true;
        end -= 1;
    }
    let lead = end > lo && bytes[lo] == b'/';
    if lead {
        lo += 1;
    }
    if end <= lo || has_odd_trailing_backslashes(&bytes[lo..end]) {
        return None;
    }

    let pat = &raw_line[lo..end];
    // Match git (`parse_path_pattern`): any `/` anywhere in the pattern (including inside `[...]`
    // character classes) anchors the rule relative to its directory.
    let has_mid_slash = pat.as_bytes().contains(&b'/');
    let mut eff_anchored = lead || has_mid_slash;
    let mut eff_pat = pat;

    // `**/leaf` (leading `**/` with a single remaining segment) matches any leaf
    // under `base`, identical to unanchored `leaf`.
    if eff_anchored {
        let mut stripped = eff_pat;
        while let Some(rest) = stripped.strip_prefix("**/") {
            stripped = rest;
        }
        if stripped.len() != eff_pat.len()
            && !stripped.is_empty()
            && pat_seg_end(stripped.as_bytes(), 0) >= stripped.len()
        {
            eff_pat = stripped;
            eff_anchored = false;
        }
    }

    Some(CompiledRule {
        matcher: RuleMatcher::classify(eff_pat, eff_anchored),
        negated,
        dir_only,
    })
}

/// Ignore rules originating from a single directory `base` (`""` for the walked root).
#[derive(Clone, Debug)]
pub struct IgnoreLayer {
    base: String,
    tiers: [Vec<CompiledRule>; 3],
    max_tier: u8,
    has_rules: bool,
}

impl IgnoreLayer {
    /// Creates an empty rule layer scoped to relative directory `base` (`""` at root).
    pub fn new(base: impl Into<String>) -> Self {
        Self {
            base: base.into(),
            tiers: [Vec::new(), Vec::new(), Vec::new()],
            max_tier: 0,
            has_rules: false,
        }
    }

    /// Parses all lines in `text` (stripping an optional leading UTF-8 BOM) at `tier`.
    pub fn add_rules(&mut self, text: &str, tier: IgnoreTier) {
        let text = text.strip_prefix('\u{FEFF}').unwrap_or(text);
        for line in text.split('\n') {
            self.add_line(line, tier);
        }
    }

    /// Parses and appends a single ignore line at `tier`.
    pub fn add_line(&mut self, line: &str, tier: IgnoreTier) {
        if let Some(rule) = parse_rule(line) {
            let idx = tier as usize;
            self.tiers[idx].push(rule);
            let t = tier as u8;
            if !self.has_rules || t > self.max_tier {
                self.max_tier = t;
            }
            self.has_rules = true;
        }
    }

    /// Whether this layer contains no active rules.
    #[inline]
    pub fn is_empty(&self) -> bool {
        !self.has_rules
    }

    /// Total number of compiled rules across all tiers in this layer.
    pub fn rule_count(&self) -> usize {
        self.tiers.iter().map(Vec::len).sum()
    }

    /// Strips `self.base` from `parent_rel`, returning the parent directory path
    /// relative to `self.base` (`""` for direct children of `self.base`), or `None`
    /// if `parent_rel` is outside `self.base`.
    #[inline]
    fn strip_base<'a>(&self, parent_rel: &'a str) -> Option<&'a str> {
        if self.base.is_empty() {
            return Some(parent_rel);
        }
        if parent_rel == self.base {
            return Some("");
        }
        parent_rel
            .strip_prefix(self.base.as_str())
            .and_then(|rest| rest.strip_prefix('/'))
    }

    fn verdict_entry_min_tier(
        &self,
        min_tier: u8,
        parent_rel: &str,
        name: &str,
        is_dir: bool,
        scratch: &mut String,
    ) -> Option<(IgnoreTier, bool)> {
        if !self.has_rules || min_tier > self.max_tier {
            return None;
        }
        let parent_sub = self.strip_base(parent_rel)?;
        let mut joined_ready = false;
        for tier_idx in (min_tier as usize..=self.max_tier as usize).rev() {
            let rules = &self.tiers[tier_idx];
            if rules.is_empty() {
                continue;
            }
            for rule in rules.iter().rev() {
                if rule.dir_only && !is_dir {
                    continue;
                }
                if rule
                    .matcher
                    .matches(parent_sub, name, scratch, &mut joined_ready)
                {
                    return Some((IgnoreTier::from_u8(tier_idx as u8), !rule.negated));
                }
            }
        }
        None
    }
}

/// Immutable, `Arc`-linked stack of directory-scoped [`IgnoreLayer`]s for lock-free
/// parallel traversal across Rayon worker threads.
///
/// Precedence follows `.git/info/exclude` < root `.gitignore` < nested `.gitignore`
/// < `.ignore`, with the last matching rule winning within each tier.
#[derive(Debug)]
pub struct IgnoreScope {
    parent: Option<Arc<IgnoreScope>>,
    layer: IgnoreLayer,
    max_tier: u8,
}

impl IgnoreScope {
    /// Pushes a non-empty [`IgnoreLayer`] onto an optional parent scope.
    pub fn push(parent: Option<Arc<IgnoreScope>>, layer: IgnoreLayer) -> Arc<Self> {
        let mut max_tier = layer.max_tier;
        if let Some(ref p) = parent {
            if p.max_tier > max_tier {
                max_tier = p.max_tier;
            }
        }
        Arc::new(Self {
            parent,
            layer,
            max_tier,
        })
    }

    /// Loads any present ignore files in `dir` (`.git/info/exclude`, `.gitignore`,
    /// `.ignore`) into a child scope chained onto `parent`.
    ///
    /// Only probes files whose corresponding directory-listing flag is `true`, so
    /// directories without ignore files incur zero extra filesystem syscalls and
    /// return `parent` unchanged.
    pub fn load_dir(
        parent: Option<Arc<IgnoreScope>>,
        dir: &Path,
        rel_prefix: &str,
        has_git: bool,
        has_gitignore: bool,
        has_ignore: bool,
    ) -> Option<Arc<Self>> {
        if !has_git && !has_gitignore && !has_ignore {
            return parent;
        }
        let mut layer = IgnoreLayer::new(rel_prefix);
        if has_git {
            if let Some(excl_path) = resolve_git_exclude_path(dir) {
                load_ignore_file(&excl_path, &mut layer, IgnoreTier::Exclude);
            }
        }
        if has_gitignore {
            load_ignore_file(&dir.join(".gitignore"), &mut layer, IgnoreTier::Gitignore);
        }
        if has_ignore {
            load_ignore_file(&dir.join(".ignore"), &mut layer, IgnoreTier::Ignore);
        }
        if layer.is_empty() {
            parent
        } else {
            Some(Self::push(parent, layer))
        }
    }

    /// Direct single-entry verdict for split `(parent_rel, name)` without re-checking
    /// ancestor directories (used during tree walks that prune ignored directories
    /// before descending).
    ///
    /// Returns `Some(true)` if ignored, `Some(false)` if explicitly un-ignored by `!`,
    /// or `None` if no rule matched.
    pub fn verdict_entry(
        &self,
        parent_rel: &str,
        name: &str,
        is_dir: bool,
        scratch: &mut String,
    ) -> Option<bool> {
        let mut best: Option<(IgnoreTier, bool)> = None;
        let mut cur: Option<&IgnoreScope> = Some(self);
        while let Some(scope) = cur {
            let min_tier = match best {
                Some((tier, _)) => {
                    let next = tier as u8 + 1;
                    if next > scope.max_tier {
                        break;
                    }
                    next
                }
                None => 0,
            };
            if let Some(hit) = scope
                .layer
                .verdict_entry_min_tier(min_tier, parent_rel, name, is_dir, scratch)
            {
                best = Some(hit);
                if hit.0 == IgnoreTier::Ignore {
                    break;
                }
            }
            cur = scope.parent.as_deref();
        }
        best.map(|(_, ignored)| ignored)
    }

    /// Convenience single-entry check for split `(parent_rel, name)` during directory
    /// traversal: returns `true` iff the winning rule ignores the entry.
    #[inline]
    pub fn is_ignored_entry(
        &self,
        parent_rel: &str,
        name: &str,
        is_dir: bool,
        scratch: &mut String,
    ) -> bool {
        matches!(
            self.verdict_entry(parent_rel, name, is_dir, scratch),
            Some(true)
        )
    }

    /// Direct single-entry verdict for a `/`-separated relative path `rel_path`.
    pub fn verdict(&self, rel_path: &str, is_dir: bool) -> Option<bool> {
        let rel = rel_path.trim_matches('/');
        if rel.is_empty() {
            return None;
        }
        let (parent_rel, name) = split_parent_name(rel);
        let mut scratch = String::new();
        self.verdict_entry(parent_rel, name, is_dir, &mut scratch)
    }

    /// Full `gitignore(5)`-semantic ignore check for `rel_path`: checks every ancestor
    /// directory prefix first (`is_dir = true`), returning `true` immediately if any
    /// ancestor directory is ignored (so `!child` inside an ignored directory cannot
    /// resurface, matching `git check-ignore`), and then checks `rel_path` itself.
    pub fn is_ignored(&self, rel_path: &str, is_dir: bool) -> bool {
        let rel = rel_path.trim_matches('/');
        if rel.is_empty() {
            return false;
        }
        let mut scratch = String::new();
        for (pos, b) in rel.bytes().enumerate() {
            if b == b'/' {
                let anc = &rel[..pos];
                if !anc.is_empty() {
                    let (anc_parent, anc_name) = split_parent_name(anc);
                    if self.is_ignored_entry(anc_parent, anc_name, true, &mut scratch) {
                        return true;
                    }
                }
            }
        }
        let (parent_rel, name) = split_parent_name(rel);
        self.is_ignored_entry(parent_rel, name, is_dir, &mut scratch)
    }
}

#[inline]
fn split_parent_name(rel: &str) -> (&str, &str) {
    rel.rsplit_once('/').unwrap_or(("", rel))
}

fn read_file_bounded(path: &Path, max_bytes: u64) -> Option<Vec<u8>> {
    // Stat before opening (follows symlinks without blocking) so FIFOs, sockets, devices, and
    // directories can never hang or be opened as ignore/pointer files.
    let meta = std::fs::metadata(path).ok()?;
    if !meta.is_file() {
        return None;
    }
    let file = std::fs::File::open(path).ok()?;
    if !file.metadata().ok()?.is_file() {
        return None;
    }
    let mut bytes = Vec::new();
    file.take(max_bytes + 1).read_to_end(&mut bytes).ok()?;
    if bytes.len() as u64 > max_bytes {
        return None;
    }
    Some(bytes)
}

fn load_ignore_file(path: &Path, layer: &mut IgnoreLayer, tier: IgnoreTier) {
    let Some(bytes) = read_file_bounded(path, MAX_IGNORE_FILE_BYTES) else {
        return;
    };
    match std::str::from_utf8(&bytes) {
        Ok(text) => layer.add_rules(text, tier),
        Err(_) => {
            // Preserve all valid UTF-8 lines even if one comment line has non-UTF-8 bytes.
            let stripped = bytes.strip_prefix(&[0xEF, 0xBB, 0xBF]).unwrap_or(&bytes);
            for line in stripped.split(|&b| b == b'\n') {
                if let Ok(s) = std::str::from_utf8(line) {
                    layer.add_line(s, tier);
                }
            }
        }
    }
}

fn first_trimmed_line(text: &str) -> &str {
    let line = text.split('\n').next().unwrap_or("");
    line.trim_matches(|c| matches!(c, ' ' | '\t' | '\r'))
}

fn parse_gitdir_pointer(repo_dir: &Path, ptr_text: &str) -> Option<PathBuf> {
    let line = first_trimmed_line(ptr_text);
    let rest = line.strip_prefix("gitdir:")?;
    let target = rest.trim_matches(|c| matches!(c, ' ' | '\t' | '\r'));
    if target.is_empty() {
        return None;
    }
    let target_path = Path::new(target);
    Some(if target_path.is_absolute() {
        target_path.to_path_buf()
    } else {
        repo_dir.join(target_path)
    })
}

fn parse_commondir(gitdir: &Path, text: &str) -> Option<PathBuf> {
    let target = first_trimmed_line(text);
    if target.is_empty() {
        return None;
    }
    let target_path = Path::new(target);
    Some(if target_path.is_absolute() {
        target_path.to_path_buf()
    } else {
        gitdir.join(target_path)
    })
}

/// Resolves the repository exclude file (`info/exclude`) for `dir/.git`,
/// supporting standard `.git` directories, symlinks, and linked-worktree or
/// submodule `.git` pointer files (`gitdir:` + optional `commondir`).
///
/// Returns `None` when `dir/.git` is absent, unreadable, or malformed.
pub fn resolve_git_exclude_path(dir: &Path) -> Option<PathBuf> {
    let git_entry = dir.join(".git");
    let meta = std::fs::metadata(&git_entry).ok()?;
    if meta.is_dir() {
        return Some(git_entry.join("info/exclude"));
    }
    if !meta.is_file() {
        return None;
    }
    let ptr_bytes = read_file_bounded(&git_entry, MAX_GIT_POINTER_BYTES)?;
    let ptr_text = std::str::from_utf8(&ptr_bytes).ok()?;
    let gitdir = parse_gitdir_pointer(dir, ptr_text)?;
    let commondir_path = gitdir.join("commondir");
    let excl_root = read_file_bounded(&commondir_path, MAX_GIT_POINTER_BYTES)
        .and_then(|b| String::from_utf8(b).ok())
        .and_then(|text| parse_commondir(&gitdir, &text))
        .unwrap_or(gitdir);
    Some(excl_root.join("info/exclude"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicU64, Ordering};

    struct TempDir(PathBuf);

    impl TempDir {
        fn new(label: &str) -> Self {
            static NEXT_ID: AtomicU64 = AtomicU64::new(0);
            let id = NEXT_ID.fetch_add(1, Ordering::Relaxed);
            let dir = std::env::temp_dir().join(format!(
                "glyph_ignore_test_{label}_{}_{id}",
                std::process::id()
            ));
            let _ = std::fs::remove_dir_all(&dir);
            std::fs::create_dir_all(&dir).expect("create temp test dir");
            Self(dir)
        }
    }

    impl std::ops::Deref for TempDir {
        type Target = Path;

        fn deref(&self) -> &Self::Target {
            &self.0
        }
    }

    impl AsRef<Path> for TempDir {
        fn as_ref(&self) -> &Path {
            &self.0
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    fn scope_from(base: &str, text: &str, tier: IgnoreTier) -> Arc<IgnoreScope> {
        let mut layer = IgnoreLayer::new(base);
        layer.add_rules(text, tier);
        IgnoreScope::push(None, layer)
    }

    #[test]
    fn glob_wildcards_question_and_star_stay_within_segment() {
        assert!(glob_match("*.rs", "main.rs"));
        assert!(glob_match("*.rs", ".rs"));
        assert!(!glob_match("*.rs", "src/main.rs"));
        assert!(glob_match("a*b*c", "axxxbyyyc"));
        assert!(glob_match("a*b*c", "abc"));
        assert!(!glob_match("a*b*c", "a/b/c"));

        assert!(glob_match("foo?.rs", "foo1.rs"));
        assert!(!glob_match("foo?.rs", "foo.rs"));
        assert!(!glob_match("foo?.rs", "foo12.rs"));
        assert!(!glob_match("a?b", "a/b"));

        // Linear-time stress: pathological star repetition must return immediately.
        let long_a = "a".repeat(256);
        assert!(!glob_match("*a*a*a*a*a*a*a*a*b", &long_a));
        assert!(glob_match("*a*a*a*a*a*a*a*a*a", &long_a));
    }

    #[test]
    fn glob_character_classes_ranges_negation_and_posix() {
        assert!(glob_match("file[0-9].rs", "file5.rs"));
        assert!(!glob_match("file[0-9].rs", "filea.rs"));
        assert!(glob_match("file[a-z].rs", "filem.rs"));
        assert!(!glob_match("file[a-z].rs", "fileM.rs"));

        // Both [!...] and [^...] negate character classes.
        assert!(glob_match("file[!0-9].rs", "filea.rs"));
        assert!(!glob_match("file[!0-9].rs", "file7.rs"));
        assert!(glob_match("file[^0-9].rs", "filez.rs"));
        assert!(!glob_match("file[^0-9].rs", "file0.rs"));
        assert!(!glob_match("a[!x]b", "a/b"));

        // Literal leading `]` and leading/trailing `-`.
        assert!(glob_match("[]a]", "]"));
        assert!(glob_match("[]a]", "a"));
        assert!(!glob_match("[!]]", "]"));
        assert!(glob_match("[!]]", "x"));
        assert!(glob_match("[-a]", "-"));
        assert!(glob_match("[a-]", "-"));

        // Inverted range fails to match; unclosed `[` matches literal `[`.
        assert!(!glob_match("[z-a]", "m"));
        assert!(glob_match("[abc", "[abc"));
        assert!(!glob_match("[abc", "a"));

        // Escaped metacharacters inside classes.
        assert!(glob_match(r"[a\-z]", "-"));
        assert!(!glob_match(r"[a\-z]", "m"));

        // POSIX classes.
        assert!(glob_match("[[:digit:]][[:alpha:]]", "7Z"));
        assert!(!glob_match("[[:digit:]][[:alpha:]]", "a7"));
        assert!(glob_match("[[:xdigit:]]+", "f+"));
        assert!(glob_match("[[:word:]]", "_"));
    }

    #[test]
    fn glob_globstar_leading_trailing_middle_and_non_globstar_triple_star() {
        // Leading **/
        assert!(glob_match("**/foo", "foo"));
        assert!(glob_match("**/foo", "a/foo"));
        assert!(glob_match("**/foo", "a/b/c/foo"));
        assert!(!glob_match("**/foo", "a/foo/bar"));

        // Trailing /**
        assert!(!glob_match("foo/**", "foo"));
        assert!(glob_match("foo/**", "foo/a"));
        assert!(glob_match("foo/**", "foo/a/b/c"));
        assert!(!glob_match("foo/**", "x/foo/a"));

        // Middle /**/
        assert!(glob_match("a/**/b", "a/b"));
        assert!(glob_match("a/**/b", "a/x/b"));
        assert!(glob_match("a/**/b", "a/x/y/z/b"));
        assert!(!glob_match("a/**/b", "a/b/c"));
        assert!(!glob_match("a/**/b", "x/a/b"));

        // Multiple globstars
        assert!(glob_match("**/foo/**/bar.rs", "foo/bar.rs"));
        assert!(glob_match("**/foo/**/bar.rs", "x/foo/y/z/bar.rs"));
        assert!(!glob_match("**/foo/**/bar.rs", "x/foo/y/baz.rs"));

        // `***` is single-segment per gitignore(5), not a globstar.
        assert!(glob_match("a/***/b", "a/mid/b"));
        assert!(!glob_match("a/***/b", "a/b"));
        assert!(!glob_match("a/***/b", "a/x/y/b"));
    }

    #[test]
    fn gitignore_parsing_comments_escapes_trailing_spaces_and_bom() {
        let rules = "\u{FEFF}# comment line\n\
                     \n\
                        \n\
                     \\#literal-hash.txt\n\
                     \\!literal-bang.txt\n\
                     trimmed.rs   \r\n\
                     trailing-space\\    \n\
                     escaped-bs\\\\   \n\
                     dangling-bs\\\n\
                     !\n\
                     /\n\
                     !/\n";
        let ig = scope_from("", rules, IgnoreTier::Gitignore);

        assert!(!ig.is_ignored("# comment line", false));
        assert!(ig.is_ignored("#literal-hash.txt", false));
        assert!(ig.is_ignored("!literal-bang.txt", false));
        assert!(ig.is_ignored("trimmed.rs", false));
        assert!(!ig.is_ignored("trimmed.rs   ", false));
        assert!(ig.is_ignored("trailing-space ", false));
        assert!(!ig.is_ignored("trailing-space", false));
        assert!(ig.is_ignored(r"escaped-bs\", false));
        assert!(!ig.is_ignored("dangling-bs\\", false));
    }

    #[test]
    fn gitignore_anchoring_and_dir_only_rules() {
        let rules = "/root_only.rs\n\
                     /root_dir/\n\
                     any_dir/\n\
                     mid/path.rs\n\
                     mid/dir/\n\
                     nested/**\n\
                     **/deep.log\n";
        let ig = scope_from("", rules, IgnoreTier::Gitignore);

        // /root_only.rs -> anchored to root
        assert!(ig.is_ignored("root_only.rs", false));
        assert!(!ig.is_ignored("sub/root_only.rs", false));

        // /root_dir/ -> anchored + dir_only
        assert!(ig.is_ignored("root_dir", true));
        assert!(!ig.is_ignored("root_dir", false));
        assert!(!ig.is_ignored("sub/root_dir", true));

        // any_dir/ -> unanchored + dir_only
        assert!(ig.is_ignored("any_dir", true));
        assert!(ig.is_ignored("a/b/any_dir", true));
        assert!(!ig.is_ignored("any_dir", false));
        assert!(!ig.is_ignored("a/any_dir", false));

        // mid/path.rs -> anchored by middle `/`
        assert!(ig.is_ignored("mid/path.rs", false));
        assert!(!ig.is_ignored("x/mid/path.rs", false));

        // mid/dir/ -> anchored + dir_only
        assert!(ig.is_ignored("mid/dir", true));
        assert!(!ig.is_ignored("mid/dir", false));
        assert!(!ig.is_ignored("x/mid/dir", true));

        // nested/** -> ignores children, NOT `nested` itself
        assert!(!ig.is_ignored("nested", true));
        assert!(ig.is_ignored("nested/a.rs", false));
        assert!(ig.is_ignored("nested/sub/b.rs", false));

        // **/deep.log -> matches at any depth
        assert!(ig.is_ignored("deep.log", false));
        assert!(ig.is_ignored("a/b/deep.log", false));
    }

    #[test]
    fn gitignore_slash_inside_character_class_anchors_rule_like_git() {
        // `[a/[z]` contains `/` inside `[...]` -> git anchors it relative to rule directory.
        let ig1 = scope_from("", "[a/[z]\n", IgnoreTier::Gitignore);
        assert!(ig1.is_ignored("a", false));
        assert!(ig1.is_ignored("z", false));
        assert!(ig1.is_ignored("a/x.rs", false));
        assert!(!ig1.is_ignored("b/a", false));
        assert!(!ig1.is_ignored("b/z", false));
        assert!(!ig1.is_ignored("b/a/x.rs", false));

        // `[]/[a-b]*` has literal leading `]` followed by `/` inside `[...]` -> root-anchored.
        let ig2 = scope_from("", "[]/[a-b]*\n", IgnoreTier::Gitignore);
        assert!(ig2.is_ignored("a.rs", false));
        assert!(ig2.is_ignored("b.rs", false));
        assert!(ig2.is_ignored("].rs", false));
        assert!(ig2.is_ignored("[.rs", false));
        assert!(!ig2.is_ignored("c/a.rs", false));
        assert!(!ig2.is_ignored("c/b.rs", false));
        assert!(!ig2.is_ignored("c/].rs", false));
        assert!(!ig2.is_ignored("c/[/a.rs", false));

        // `[a/b]` and `[a\/b]` are also anchored; `**/[a/[z]` strips leading `**/` and matches at any depth.
        let ig3 = scope_from("", "[a/b]\n", IgnoreTier::Gitignore);
        assert!(ig3.is_ignored("a", false));
        assert!(ig3.is_ignored("b", false));
        assert!(!ig3.is_ignored("sub/a", false));
        assert!(!ig3.is_ignored("sub/b", false));

        let ig4 = scope_from("", "**/[a/[z]\n", IgnoreTier::Gitignore);
        assert!(ig4.is_ignored("a", false));
        assert!(ig4.is_ignored("b/a", false));
        assert!(ig4.is_ignored("b/z", false));
    }

    #[test]
    fn ignored_parent_dir_cannot_be_negated_back_but_wildcard_inside_can() {
        // Ignoring the directory itself prunes all descendants even if a child has `!`.
        let pruned = scope_from("", "gen/\n!gen/keep.rs\n", IgnoreTier::Gitignore);
        assert!(pruned.is_ignored("gen", true));
        assert!(pruned.is_ignored("gen/keep.rs", false));
        assert!(pruned.is_ignored("gen/sub/keep.rs", false));

        // Ignoring `gen/*` leaves directory `gen` un-ignored so `!gen/keep.rs` resurfaces!
        let selective = scope_from("", "gen/*\n!gen/keep.rs\n", IgnoreTier::Gitignore);
        assert!(!selective.is_ignored("gen", true));
        assert!(selective.is_ignored("gen/drop.rs", false));
        assert!(!selective.is_ignored("gen/keep.rs", false));

        // Negating the directory itself allows descending into it.
        let unpruned_dir = scope_from("", "gen/\n!gen/\ngen/*.tmp\n", IgnoreTier::Gitignore);
        assert!(!unpruned_dir.is_ignored("gen", true));
        assert!(!unpruned_dir.is_ignored("gen/keep.rs", false));
        assert!(unpruned_dir.is_ignored("gen/drop.tmp", false));
    }

    #[test]
    fn tier_and_nested_scope_precedence() {
        // Root layer: exclude < root .gitignore < root .ignore
        let mut root_layer = IgnoreLayer::new("");
        root_layer.add_rules("*.excl\n*.shared\n", IgnoreTier::Exclude);
        root_layer.add_rules(
            "!keep.excl\n*.log\n!root_override.shared\n",
            IgnoreTier::Gitignore,
        );
        root_layer.add_rules("!dot_ignore_wins.log\n*.from_ignore\n", IgnoreTier::Ignore);
        let root_scope = IgnoreScope::push(None, root_layer);

        // Nested layer under `sub`: overrides root .gitignore, but root .ignore still outranks nested .gitignore.
        let mut sub_layer = IgnoreLayer::new("sub");
        sub_layer.add_rules(
            "!nested_keep.log\ndot_ignore_wins.log\n!cant_beat_root_ignore.from_ignore\n/local_only.rs\n",
            IgnoreTier::Gitignore,
        );
        let sub_scope = IgnoreScope::push(Some(Arc::clone(&root_scope)), sub_layer);

        // Exclude overridden by root .gitignore
        assert!(sub_scope.is_ignored("a.excl", false));
        assert!(!sub_scope.is_ignored("keep.excl", false));
        assert!(!sub_scope.is_ignored("root_override.shared", false));

        // Nested .gitignore overrides root .gitignore
        assert!(sub_scope.is_ignored("sub/drop.log", false));
        assert!(!sub_scope.is_ignored("sub/nested_keep.log", false));
        // But does not leak outside `sub`
        assert!(sub_scope.is_ignored("other/nested_keep.log", false));

        // Anchored rule inside `sub/.gitignore` is relative to `sub`!
        assert!(sub_scope.is_ignored("sub/local_only.rs", false));
        assert!(!sub_scope.is_ignored("sub/deeper/local_only.rs", false));

        // `.ignore` tier outranks nested `.gitignore`
        assert!(!sub_scope.is_ignored("sub/dot_ignore_wins.log", false));
        assert!(sub_scope.is_ignored("sub/cant_beat_root_ignore.from_ignore", false));

        // Nested `.ignore` overrides root `.ignore`
        let mut sub_ignore_layer = IgnoreLayer::new("sub");
        sub_ignore_layer.add_rules("!nested_ignore_wins.from_ignore\n", IgnoreTier::Ignore);
        let sub2 = IgnoreScope::push(Some(sub_scope), sub_ignore_layer);
        assert!(!sub2.is_ignored("sub/nested_ignore_wins.from_ignore", false));
    }

    #[test]
    fn resolve_git_exclude_handles_dir_worktree_submodule_and_malformed_file() {
        let root = TempDir::new("git_exclude");

        // 1. Standard `.git` directory
        let std_repo = root.join("std_repo");
        std::fs::create_dir_all(std_repo.join(".git/info")).unwrap();
        std::fs::write(std_repo.join(".git/info/exclude"), "*.std\n").unwrap();
        assert_eq!(
            resolve_git_exclude_path(&std_repo),
            Some(std_repo.join(".git/info/exclude"))
        );

        // 2. Linked worktree `.git` file pointing to gitdir with `commondir`
        let common_git = root.join("main_repo/.git");
        let wt_gitdir = common_git.join("worktrees/wt1");
        let wt_dir = root.join("wt1");
        std::fs::create_dir_all(common_git.join("info")).unwrap();
        std::fs::create_dir_all(&wt_gitdir).unwrap();
        std::fs::create_dir_all(&wt_dir).unwrap();
        std::fs::write(common_git.join("info/exclude"), "*.wt\n").unwrap();
        std::fs::write(wt_gitdir.join("commondir"), "../..\n").unwrap();
        std::fs::write(
            wt_dir.join(".git"),
            format!("gitdir: {}\n", wt_gitdir.display()),
        )
        .unwrap();
        let resolved = resolve_git_exclude_path(&wt_dir).expect("worktree exclude path");
        assert_eq!(
            std::fs::canonicalize(&resolved).unwrap(),
            std::fs::canonicalize(common_git.join("info/exclude")).unwrap()
        );

        // 3. Submodule `.git` file with relative gitdir and no commondir
        let sub_repo = root.join("outer/sub");
        let sub_gitdir = root.join("outer/.git/modules/sub");
        std::fs::create_dir_all(&sub_repo).unwrap();
        std::fs::create_dir_all(sub_gitdir.join("info")).unwrap();
        std::fs::write(sub_gitdir.join("info/exclude"), "*.sub\n").unwrap();
        std::fs::write(sub_repo.join(".git"), "gitdir: ../.git/modules/sub\n").unwrap();
        let sub_resolved = resolve_git_exclude_path(&sub_repo).expect("submodule exclude path");
        assert_eq!(
            std::fs::canonicalize(&sub_resolved).unwrap(),
            std::fs::canonicalize(sub_gitdir.join("info/exclude")).unwrap()
        );

        // 4. Malformed `.git` pointer file returns None gracefully
        let bad_repo = root.join("bad_repo");
        std::fs::create_dir_all(&bad_repo).unwrap();
        std::fs::write(bad_repo.join(".git"), "not a valid gitdir pointer\n").unwrap();
        assert_eq!(resolve_git_exclude_path(&bad_repo), None);

        // 5. Missing `.git` returns None gracefully
        let no_git = root.join("no_git");
        std::fs::create_dir_all(&no_git).unwrap();
        assert_eq!(resolve_git_exclude_path(&no_git), None);
    }
}
