//! Unit and property-based tests for two-state Gotoh / Smith-Waterman alignment, `fzf` extended
//! query syntax, multi-field negation / OR semantics, Unicode folding, and ranking quality.

use super::gotoh::{boundary_after_char, fold_char};
use super::*;

#[test]
fn token_scoring_preserves_strict_tier_hierarchy() {
    let mut scratch = FuzzyScratch::new();
    let exact = scratch
        .score_fields("dock", &[("dock", 0, MatchMode::Fuzzy)])
        .unwrap();
    let prefix = scratch
        .score_fields("dock", &[("dock_width", 0, MatchMode::Fuzzy)])
        .unwrap();
    let boundary = scratch
        .score_fields("dock", &[("toggle dock", 0, MatchMode::Fuzzy)])
        .unwrap();
    let substr = scratch
        .score_fields("dock", &[("undocked", 0, MatchMode::Fuzzy)])
        .unwrap();
    let fuzzy = scratch
        .score_fields("dock", &[("dark outline click", 0, MatchMode::Fuzzy)])
        .unwrap();
    assert!(
        exact > prefix && prefix > boundary && boundary > substr && substr > fuzzy,
        "tier order violated: exact={exact} prefix={prefix} boundary={boundary} substr={substr} fuzzy={fuzzy}"
    );
}

#[test]
fn gotoh_dp_prefers_word_boundary_camel_case_path_and_contiguous_matches() {
    let mut scratch = FuzzyScratch::new();

    // Word boundary contiguous ("xx_td") outscores scattered ("t_xxxxx_d").
    let s_scat = scratch
        .score("td", "t_xxxxx_d", CaseMode::Insensitive)
        .unwrap();
    let s_cont = scratch.score("td", "xx_td", CaseMode::Insensitive).unwrap();
    assert!(
        s_cont > s_scat,
        "contiguous boundary ({s_cont}) should beat scattered ({s_scat})"
    );

    // camelCase boundary bonus beats lowercase interior.
    let s_camel = scratch
        .score("fb", "fooBar", CaseMode::Insensitive)
        .unwrap();
    let s_plain = scratch
        .score("fb", "foobar", CaseMode::Insensitive)
        .unwrap();
    assert!(
        s_camel > s_plain,
        "camelCase ({s_camel}) should beat plain lowercase ({s_plain})"
    );

    // Path separator ('/' / '\\') outranks delimiter ('_'), which outranks interior.
    let s_path = scratch
        .score("main", "src/main.rs", CaseMode::Insensitive)
        .unwrap();
    let s_delim = scratch
        .score("main", "src_main.rs", CaseMode::Insensitive)
        .unwrap();
    let s_inner = scratch
        .score("main", "srcxmain.rs", CaseMode::Insensitive)
        .unwrap();
    assert!(
        s_path > s_delim && s_delim > s_inner,
        "path ({s_path}) > delim ({s_delim}) > interior ({s_inner})"
    );

    // Affine gap-open penalty: one 2-char gap ("a__bc") outscores two 1-char gaps ("a_b_c" without delimiters).
    let s_one_gap = scratch.score("abc", "axxbc", CaseMode::Sensitive).unwrap();
    let s_two_gaps = scratch.score("abc", "axbxc", CaseMode::Sensitive).unwrap();
    assert!(
        s_one_gap > s_two_gaps,
        "one affine gap + consecutive ({s_one_gap}) should beat two separate gaps ({s_two_gaps})"
    );

    // Match indices align to optimal boundary occurrence rather than greedy first hit.
    let m = scratch
        .match_indices("td", "t_xxxxx_td", CaseMode::Insensitive)
        .unwrap();
    assert_eq!(m.positions, vec![8, 9]);
}

#[test]
fn case_modes_smart_sensitive_and_insensitive_work_on_ascii_and_unicode() {
    let mut scratch = FuzzyScratch::new();

    // Smart mode folds lowercase needles, stays case-sensitive when needle has uppercase.
    assert_eq!(resolve_case_fold(CaseMode::Smart, "dock"), CaseFold::Fold);
    assert_eq!(
        resolve_case_fold(CaseMode::Smart, "Dock"),
        CaseFold::Sensitive
    );
    assert_eq!(resolve_case_fold(CaseMode::Smart, "café"), CaseFold::Fold);
    assert_eq!(
        resolve_case_fold(CaseMode::Smart, "Café"),
        CaseFold::Sensitive
    );

    assert!(scratch
        .score("dock", "DockWidth", CaseMode::Smart)
        .is_some());
    assert!(scratch
        .score("Dock", "dockwidth", CaseMode::Smart)
        .is_none());
    assert!(scratch
        .score("Dock", "DockWidth", CaseMode::Smart)
        .is_some());
    assert!(scratch
        .score("DOCK", "dockwidth", CaseMode::Insensitive)
        .is_some());

    // Exact case beats case-folded match via PENALTY_CASE.
    let exact_case = scratch.score("abc", "abc", CaseMode::Insensitive).unwrap();
    let folded_case = scratch.score("abc", "ABC", CaseMode::Insensitive).unwrap();
    assert_eq!(exact_case - folded_case, 3 * PENALTY_CASE);

    // Unicode folding (`É` <-> `é`, `Ω` <-> `ω`, `ſ` -> `s`, `K` -> `k`) and UTF-8 byte positions.
    let uni = scratch
        .match_indices("café", "My Café Theme", CaseMode::Insensitive)
        .unwrap();
    assert_eq!(uni.positions, vec![3, 4, 5, 6]);
    assert!(scratch.score("ω", "ΑΩ", CaseMode::Insensitive).is_some());
    assert!(scratch.score("s", "ſ", CaseMode::Insensitive).is_some());
    assert!(scratch.score("k", "K", CaseMode::Insensitive).is_some());

    // Unicode camelCase boundary (`éB` earns BONUS_CAMEL).
    let uni_camel = scratch
        .score("b", "caféBar", CaseMode::Insensitive)
        .unwrap();
    let uni_plain = scratch
        .score("b", "cafébar", CaseMode::Insensitive)
        .unwrap();
    assert!(
        uni_camel > uni_plain,
        "Unicode camelCase ({uni_camel}) should beat plain ({uni_plain})"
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

#[test]
fn parse_query_covers_full_fzf_extended_syntax_and_or_sets() {
    let parsed = parse_query(
        "^core 'exact 'word' go$ | rb$ | py$ ^whole$ !neg !'invf !^npre !nsuf$ !^nwh$",
        QueryMode::Fuzzy,
    );
    assert_eq!(parsed.term_sets.len(), 10);
    assert_eq!(
        parsed.term_sets[0],
        vec![QueryTerm {
            kind: TermKind::Prefix,
            negate: false,
            text: "core".to_owned()
        }]
    );
    assert_eq!(
        parsed.term_sets[1],
        vec![QueryTerm {
            kind: TermKind::Exact,
            negate: false,
            text: "exact".to_owned()
        }]
    );
    assert_eq!(
        parsed.term_sets[2],
        vec![QueryTerm {
            kind: TermKind::Boundary,
            negate: false,
            text: "word".to_owned()
        }]
    );
    assert_eq!(
        parsed.term_sets[3],
        vec![
            QueryTerm {
                kind: TermKind::Suffix,
                negate: false,
                text: "go".to_owned()
            },
            QueryTerm {
                kind: TermKind::Suffix,
                negate: false,
                text: "rb".to_owned()
            },
            QueryTerm {
                kind: TermKind::Suffix,
                negate: false,
                text: "py".to_owned()
            },
        ]
    );
    assert_eq!(
        parsed.term_sets[4],
        vec![QueryTerm {
            kind: TermKind::Whole,
            negate: false,
            text: "whole".to_owned()
        }]
    );
    assert_eq!(
        parsed.term_sets[5],
        vec![QueryTerm {
            kind: TermKind::Exact,
            negate: true,
            text: "neg".to_owned()
        }]
    );
    assert_eq!(
        parsed.term_sets[6],
        vec![QueryTerm {
            kind: TermKind::Fuzzy,
            negate: true,
            text: "invf".to_owned()
        }]
    );
    assert_eq!(
        parsed.term_sets[7],
        vec![QueryTerm {
            kind: TermKind::Prefix,
            negate: true,
            text: "npre".to_owned()
        }]
    );
    assert_eq!(
        parsed.term_sets[8],
        vec![QueryTerm {
            kind: TermKind::Suffix,
            negate: true,
            text: "nsuf".to_owned()
        }]
    );
    assert_eq!(
        parsed.term_sets[9],
        vec![QueryTerm {
            kind: TermKind::Whole,
            negate: true,
            text: "nwh".to_owned()
        }]
    );
}

#[test]
fn parse_query_handles_escaped_spaces_pipes_and_marker_only_tokens() {
    let parsed = parse_query(r"foo\ bar | baz\ qux \|", QueryMode::Fuzzy);
    assert_eq!(parsed.term_sets.len(), 2);
    assert_eq!(parsed.term_sets[0].len(), 2);
    assert_eq!(parsed.term_sets[0][0].text, "foo bar");
    assert_eq!(parsed.term_sets[0][1].text, "baz qux");
    assert_eq!(parsed.term_sets[1][0].text, "|");

    // Marker-only tokens drop cleanly (matching fzf).
    let markers = parse_query("! ^ ' !^ !' ^$ !^$ '$ !'$ |", QueryMode::Fuzzy);
    assert!(markers.term_sets.is_empty());

    // Lone `$` and `!$` stay literal `$`.
    let dollars = parse_query("$ !$", QueryMode::Fuzzy);
    assert_eq!(dollars.term_sets.len(), 2);
    assert_eq!(dollars.term_sets[0][0].kind, TermKind::Fuzzy);
    assert_eq!(dollars.term_sets[0][0].text, "$");
    assert_eq!(dollars.term_sets[1][0].kind, TermKind::Exact);
    assert!(dollars.term_sets[1][0].negate);
    assert_eq!(dollars.term_sets[1][0].text, "$");

    // Exact query mode flips bare words to Exact and `'word` to Fuzzy.
    let exact_mode = parse_query("bare 'fuzzy 'bound'", QueryMode::Exact);
    assert_eq!(exact_mode.term_sets[0][0].kind, TermKind::Exact);
    assert_eq!(exact_mode.term_sets[1][0].kind, TermKind::Fuzzy);
    assert_eq!(exact_mode.term_sets[2][0].kind, TermKind::Boundary);
}

#[test]
fn fzf_operators_evaluate_correctly_on_lines_and_multi_field_candidates() {
    let mut scratch = FuzzyScratch::new();
    let score = |s: &mut FuzzyScratch, q: &str, h: &str| {
        s.score_query(q, h, QueryMode::Fuzzy, CaseMode::Insensitive)
    };

    // `'exact` rejects scattered subsequences, accepts contiguous substrings.
    assert!(score(&mut scratch, "'dock", "Toggle Dock Sidebar").is_some());
    assert!(score(&mut scratch, "'td", "Toggle Dock").is_none());

    // `'boundary'` requires word boundaries on both edges.
    assert!(score(&mut scratch, "'dock'", "Toggle Dock Sidebar").is_some());
    assert!(score(&mut scratch, "'dock'", "Toggle dock_width").is_some());
    assert!(score(&mut scratch, "'dock'", "undocked").is_none());

    // `^prefix`, `suffix$`, `^whole$` (with edge whitespace trimming unless needle has spaces).
    assert!(score(&mut scratch, "^toggle", "Toggle Minimap").is_some());
    assert!(score(&mut scratch, "^toggle", "  Toggle Minimap").is_some());
    assert!(score(&mut scratch, "^minimap", "Toggle Minimap").is_none());
    assert!(score(&mut scratch, "minimap$", "Toggle Minimap").is_some());
    assert!(score(&mut scratch, "minimap$", "Toggle Minimap  ").is_some());
    assert!(score(&mut scratch, "toggle$", "Toggle Minimap").is_none());
    assert!(score(&mut scratch, "^toggle minimap$", "Toggle Minimap").is_some());
    assert!(score(&mut scratch, "^toggle$", "Toggle Minimap").is_none());

    // `!negate` (inverse-exact) vs `!'inv-fuzzy` (inverse-fuzzy), `!^prefix`, `!suffix$`.
    assert!(score(&mut scratch, "^f !foo", "f_o_o").is_some());
    assert!(score(&mut scratch, "^f !foo", "foobar").is_none());
    assert!(score(&mut scratch, "^f !'foo", "f_o_o").is_none());
    assert!(score(&mut scratch, "toggle !^open", "Toggle Dock").is_some());
    assert!(score(&mut scratch, "toggle !^toggle", "Toggle Dock").is_none());
    assert!(score(&mut scratch, "toggle !hud$", "Toggle Minimap").is_some());
    assert!(score(&mut scratch, "toggle !hud$", "Toggle Perf HUD").is_none());

    // `|` OR clauses combined with AND (`^core go$ | rb$ | py$`).
    assert!(score(&mut scratch, "^core go$ | rb$ | py$", "core/main.go").is_some());
    assert!(score(&mut scratch, "^core go$ | rb$ | py$", "core/app.py").is_some());
    assert!(score(&mut scratch, "^core go$ | rb$ | py$", "core/lib.rs").is_none());
    assert!(score(&mut scratch, "^core go$ | rb$ | py$", "other/main.go").is_none());

    // Multi-field negation: rejects candidate if ANY field matches negated term.
    let cand = [
        ("Toggle Perf HUD", 600, MatchMode::Fuzzy),
        ("toggle_perf_hud", 400, MatchMode::Fuzzy),
        ("Show frame timing overlay", 160, MatchMode::Substring),
        ("behavior", 220, MatchMode::CategoryPrefix),
    ];
    assert!(scratch.score_fields("toggle", &cand).is_some());
    assert!(scratch.score_fields("toggle !hud", &cand).is_none());
    assert!(scratch.score_fields("toggle !timing", &cand).is_none());
    assert!(scratch.score_fields("toggle !behavior", &cand).is_none());
    assert!(scratch.score_fields("toggle !^show", &cand).is_none());
    assert!(scratch.score_fields("toggle !overlay$", &cand).is_none());
    assert!(scratch.score_fields("toggle !minimap", &cand).is_some());

    // Multi-field OR (`a | b`): accepts if either branch matches across fields.
    assert!(scratch.score_fields("minimap | timing", &cand).is_some());
    assert!(scratch.score_fields("nonexistent | hud", &cand).is_some());
    assert!(scratch
        .score_fields("nonexistent | missing", &cand)
        .is_none());
}

#[test]
fn palette_catalog_scorer_supports_extended_fzf_queries_and_preserves_plain_ranking() {
    let mut scratch = FuzzyScratch::new();
    let hud = ("Toggle Perf HUD", "Apps & Stage", None);
    let mini = ("Toggle Minimap", "View & Workspaces", None);
    let fx = ("App: Firefox", "Apps & Stage", Some("web browser mozilla"));

    // Plain ranking: exact > prefix > fuzzy > keyword.
    let exact = scratch
        .score_catalog_entry("Toggle Minimap", mini.0, mini.1, mini.2)
        .unwrap();
    let prefix = scratch
        .score_catalog_entry("Toggle", mini.0, mini.1, mini.2)
        .unwrap();
    let fuzzy = scratch
        .score_catalog_entry("tmm", mini.0, mini.1, mini.2)
        .unwrap();
    let kw = scratch
        .score_catalog_entry("browser", fx.0, fx.1, fx.2)
        .unwrap();
    assert!(exact > prefix && prefix > fuzzy && fuzzy > kw);

    // Extended fzf queries in Command Palette.
    assert!(scratch
        .score_catalog_entry("^toggle !hud", mini.0, mini.1, mini.2)
        .is_some());
    assert!(scratch
        .score_catalog_entry("^toggle !hud", hud.0, hud.1, hud.2)
        .is_none());
    assert!(scratch
        .score_catalog_entry("minimap | browser", mini.0, mini.1, mini.2)
        .is_some());
    assert!(scratch
        .score_catalog_entry("minimap | browser", fx.0, fx.1, fx.2)
        .is_some());
    assert!(scratch
        .score_catalog_entry("minimap | browser", hud.0, hud.1, hud.2)
        .is_none());
    // Negation against extra_blob rejects Firefox.
    assert!(scratch
        .score_catalog_entry("app !mozilla", fx.0, fx.1, fx.2)
        .is_none());
}

#[test]
fn palette_fuzzy_tier_ranks_contiguous_word_hits_above_scattered_and_avoids_4_word_saturation() {
    let mut scratch = FuzzyScratch::new();

    // Regression probe: literal contiguous `"open"` + fuzzy `"stg"` must strictly outrank
    // scattered `"open"` + fuzzy `"stg"`.
    let open_settings = scratch
        .score_catalog_entry("open stg", "Open Settings", "Apps & Stage", None)
        .expect("Open Settings must match");
    let ops_storage = scratch
        .score_catalog_entry(
            "open stg",
            "Operations Pending Storage",
            "Apps & Stage",
            None,
        )
        .expect("Operations Pending Storage must match");
    assert!(
        open_settings > ops_storage,
        "expected 'Open Settings' ({open_settings}) > 'Operations Pending Storage' ({ops_storage})"
    );

    // Even a very long scattered fuzzy word cannot outrank a contiguous substring word hit (`120`).
    let long_contig = scratch
        .score_catalog_entry(
            "abcdefghijklmnop xy",
            "abcdefghijklmnop x_z_y",
            "Apps & Stage",
            None,
        )
        .unwrap();
    let long_scattered = scratch
        .score_catalog_entry(
            "abcdefghijklmnop xy",
            "abcdefghijklm_nop x_z_y",
            "Apps & Stage",
            None,
        )
        .unwrap();
    assert!(
        long_contig > long_scattered,
        "contiguous long word ({long_contig}) must beat scattered ({long_scattered})"
    );

    // 4-word query (3 substring hits + 1 fuzzy hit) must NOT saturate into a tie.
    let four_word_tight = scratch
        .score_catalog_entry(
            "alpha beta gamma stg",
            "Alpha Beta Gamma Settings",
            "Apps & Stage",
            None,
        )
        .unwrap();
    let four_word_wide = scratch
        .score_catalog_entry(
            "alpha beta gamma stg",
            "Alpha Beta Gamma Some Terrible Long Gap",
            "Apps & Stage",
            None,
        )
        .unwrap();
    assert!(
        four_word_tight > four_word_wide,
        "4-word fuzzy query must not saturate: tight={four_word_tight} wide={four_word_wide}"
    );

    // Per-token Gotoh DP fuzzy fallback on `extra_blob`: `shenplan` matches a hyphenated
    // token in `extra_blob` even when the visible label is a generic shell like `Terminal: zsh`,
    // without matching scattered letters across unrelated whitespace-separated tags.
    scratch.prepare_query("shenplan", QueryMode::Fuzzy, CaseMode::Insensitive);
    let blob_hit = scratch
        .score_prepared_catalog_detailed(
            "Terminal: zsh",
            "Fleet & Terminals",
            Some("zsh agent-windowing-shenanigans-plan default terminal shell pane jump"),
        )
        .expect("shenplan must fuzzy-match hyphenated token in extra_blob");
    assert_eq!(blob_hit.tier, CatalogMatchTier::Metadata);
    assert!(
        blob_hit.score < 780,
        "per-token blob fuzzy ({}) must stay below exact metadata substring (780)",
        blob_hit.score
    );
    assert_eq!(
        scratch.score_prepared_catalog_detailed(
            "Terminal: zsh",
            "Fleet & Terminals",
            Some("shell help end node plan"),
        ),
        None,
        "per-token blob fuzzy must not stitch characters across separate unrelated words"
    );

    // Mixed query: one term fuzzy-matches the label while the other hits `extra_blob` by substring.
    scratch.prepare_query("trml term-42", QueryMode::Fuzzy, CaseMode::Insensitive);
    let mixed = scratch
        .score_prepared_catalog_detailed(
            "Terminal: zsh",
            "Fleet & Terminals",
            Some("zsh term-42 default"),
        )
        .expect("label-fuzzy + blob-substring mixed query must match");
    assert_eq!(mixed.tier, CatalogMatchTier::Metadata);
}

#[test]
fn greedy_fallback_handles_long_needles_and_wide_haystacks_cleanly() {
    let mut scratch = FuzzyScratch::new();
    // Window wider than MAX_DP_HAYSTACK (4096).
    let mut hay = String::with_capacity(MAX_DP_HAYSTACK + 512);
    hay.push('a');
    for _ in 0..(MAX_DP_HAYSTACK + 100) {
        hay.push('x');
    }
    hay.push_str("_abc");
    let m = scratch
        .match_indices("abc", &hay, CaseMode::Insensitive)
        .unwrap();
    assert_eq!(m.positions.len(), 3);
    // Two-start greedy prefers the late contiguous `_abc` over early scattered `a...bc`.
    assert_eq!(
        m.positions,
        vec![hay.len() - 3, hay.len() - 2, hay.len() - 1]
    );

    // Needle longer than MAX_DP_NEEDLE (256).
    let long_needle = "a".repeat(MAX_DP_NEEDLE + 10);
    let long_hay = format!("xx{}yy", long_needle);
    assert!(scratch
        .score(&long_needle, &long_hay, CaseMode::Sensitive)
        .is_some());

    // Unicode wide window (> MAX_DP_HAYSTACK).
    let mut uni_hay = String::from("é");
    for _ in 0..(MAX_DP_HAYSTACK + 50) {
        uni_hay.push('x');
    }
    uni_hay.push_str("_éü");
    let um = scratch
        .match_indices("éü", &uni_hay, CaseMode::Insensitive)
        .unwrap();
    assert_eq!(um.positions.len(), 2);
}

/// Independent exhaustive oracle over every strictly increasing subsequence
/// `0 <= i_0 < ... < i_{m-1} < n` using the exact Gotoh scoring weights, sharing no DP rows or
/// recurrence code with production.
fn brute_force_gotoh(needle: &str, hay: &str, mode: CaseMode) -> Option<i32> {
    let n_chars: Vec<char> = needle.chars().collect();
    let h_chars: Vec<char> = hay.chars().collect();
    if n_chars.is_empty() {
        return Some(0);
    }
    if n_chars.len() > h_chars.len() {
        return None;
    }
    let fold = resolve_case_fold(mode, needle) == CaseFold::Fold;
    let n_cmp: Vec<char> = n_chars
        .iter()
        .map(|&c| if fold { fold_char(c) } else { c })
        .collect();
    let h_cmp: Vec<char> = h_chars
        .iter()
        .map(|&c| if fold { fold_char(c) } else { c })
        .collect();

    fn bon(h: &[char], idx: usize) -> i32 {
        if idx == 0 {
            BONUS_FIRST
        } else {
            i32::from(boundary_after_char(h[idx - 1], h[idx]))
        }
    }

    #[expect(
        clippy::too_many_arguments,
        reason = "test-only exhaustive DFS reference oracle"
    )]
    fn dfs(
        n_raw: &[char],
        n_cmp: &[char],
        h_raw: &[char],
        h_cmp: &[char],
        fold: bool,
        lo: usize,
        pos: &mut Vec<usize>,
        best: &mut Option<i32>,
    ) {
        if pos.len() == n_raw.len() {
            let p0 = pos[0];
            let cpen0 = if fold && h_raw[p0] != n_raw[0] {
                PENALTY_CASE
            } else {
                0
            };
            let mut s = SCORE_MATCH + bon(h_raw, p0) - cpen0;
            for k in 1..pos.len() {
                let prev = pos[k - 1];
                let cur = pos[k];
                let gap = cur - prev - 1;
                let cpen = if fold && h_raw[cur] != n_raw[k] {
                    PENALTY_CASE
                } else {
                    0
                };
                if gap == 0 {
                    s += SCORE_MATCH + BONUS_CONSECUTIVE - cpen;
                } else {
                    s += SCORE_MATCH + bon(h_raw, cur)
                        - (PENALTY_GAP_START + PENALTY_GAP_EXT * (gap as i32 - 1))
                        - cpen;
                }
            }
            *best = Some(best.map_or(s, |b| b.max(s)));
            return;
        }
        let rem = n_raw.len() - pos.len();
        for i in lo..=(h_raw.len() - rem) {
            if h_cmp[i] == n_cmp[pos.len()] {
                pos.push(i);
                dfs(n_raw, n_cmp, h_raw, h_cmp, fold, i + 1, pos, best);
                pos.pop();
            }
        }
    }

    let mut pos = Vec::with_capacity(n_chars.len());
    let mut best = None;
    dfs(
        &n_chars, &n_cmp, &h_chars, &h_cmp, fold, 0, &mut pos, &mut best,
    );
    best
}

/// Promise: two-state Gotoh DP matches the exhaustive maximum-scoring alignment over all valid
/// subsequences on short ASCII and Unicode strings across `Smart`, `Sensitive`, and `Insensitive`
/// modes, and `match_indices` produces strictly increasing valid UTF-8 byte offsets whose exact
/// alignment score equals `score`.
///
/// Method: 1,000-trial `glyph_verify::check` ShortLex-shrinking `Tape` PBT comparing
/// `FuzzyScratch::score` and `FuzzyScratch::match_indices` against `brute_force_gotoh`.
#[test]
fn gotoh_dp_matches_exhaustive_best_alignment_on_short_ascii_and_unicode_strings() {
    use glyph_verify::{check, Tape, TrialOptions};

    const POOL: &[char] = &[
        'a', 'b', 'a', 'b', 'A', 'B', ' ', '/', '\\', '-', '_', '.', '+', ':', '(', ')', ',', 'é',
        'É', '日', '🦀',
    ];
    const DENSE_ASCII: &[char] = &['a', 'b', 'A', 'B', '_', '/'];
    let draw_char = |t: &mut Tape, ascii_only: bool| {
        let k = t.pick(POOL.len() as u64) as usize;
        if ascii_only {
            DENSE_ASCII[k % DENSE_ASCII.len()]
        } else {
            POOL[k]
        }
    };

    let mut scratch = FuzzyScratch::new();
    let (mut matched, mut missed) = (0u64, 0u64);
    let opts = TrialOptions {
        name: "gotoh_dp_alignment".to_owned(),
        seed: 0x6070_f221,
        trials: 1_000,
        shrink_replays: 512,
        ..TrialOptions::default()
    };
    check(&opts, |tape| {
        let ascii_only = tape.bool();
        let hay_chars = tape.vec(14, |t| draw_char(t, ascii_only));
        let pick_mode = tape.pick(3);
        let needle_chars: Vec<char> = if pick_mode == 0 || hay_chars.is_empty() {
            tape.vec(6, |t| draw_char(t, ascii_only))
        } else {
            let mut idxs = tape.vec(6, |t| t.pick(POOL.len() as u64) as usize % hay_chars.len());
            idxs.sort_unstable();
            if pick_mode == 1 {
                idxs.dedup();
            }
            idxs.into_iter().map(|i| hay_chars[i]).collect()
        };
        let case_mode = match tape.pick(3) {
            0 => CaseMode::Insensitive,
            1 => CaseMode::Sensitive,
            _ => CaseMode::Smart,
        };
        let needle: String = needle_chars.into_iter().collect();
        let hay: String = hay_chars.into_iter().collect();

        let expected = brute_force_gotoh(&needle, &hay, case_mode);
        let got_score = scratch.score(&needle, &hay, case_mode);
        let got_match = scratch.match_indices(&needle, &hay, case_mode);
        if got_score != expected || got_match.as_ref().map(|m| m.score) != expected {
            tape.show("needle", &needle);
            tape.show("hay", &hay);
            tape.show("mode", format!("{case_mode:?}"));
            tape.show("got_score", format!("{got_score:?}"));
            tape.show("got_match", format!("{got_match:?}"));
            tape.show("expected", format!("{expected:?}"));
            return false;
        }
        if let Some(m) = got_match {
            if m.positions.len() != needle.chars().count()
                || !m.positions.windows(2).all(|w| w[0] < w[1])
                || !m.positions.iter().all(|&p| hay.is_char_boundary(p))
            {
                tape.show("bad_positions", format!("{:?}", m.positions));
                return false;
            }
        }
        matched += u64::from(got_score.is_some());
        missed += u64::from(got_score.is_none());
        true
    })
    .assert_ok();
    assert!(
        matched > 0 && missed > 0,
        "matched={matched}, missed={missed}"
    );
}

#[test]
fn ascii_fast_path_matches_unicode_dp_path_across_all_case_modes() {
    let mut scratch = FuzzyScratch::new();
    let cases = [
        ("t", "Toggle Perf HUD"),
        ("td", "t_xxxxx_td"),
        ("fb", "fooBar_foo_bar"),
        ("main", "crates/glyph-host/src/main.rs"),
        ("abc", "a_b_c xabc"),
        ("DkW", "DockSidebarWidth"),
        ("super+t", "Super+T"),
    ];
    for &(needle, hay) in &cases {
        // Append a non-ASCII suffix with no ASCII letters to force `score_unicode` while
        // keeping the exact same ASCII character occurrences and optimal window.
        let hay_uni = format!("{hay} — 日本");
        for mode in [CaseMode::Insensitive, CaseMode::Sensitive, CaseMode::Smart] {
            let ascii_m = scratch.match_indices(needle, hay, mode);
            let uni_m = scratch.match_indices(needle, &hay_uni, mode);
            assert_eq!(
                ascii_m, uni_m,
                "ASCII vs Unicode parity mismatch for needle={needle:?}, hay={hay:?}, mode={mode:?}"
            );
        }
    }
}

#[test]
fn stage_palette_and_settings_support_fzf_extended_queries_end_to_end() {
    use crate::keybinds::KeybindRegistry;
    use crate::live_config::StageLiveConfig;
    use crate::palette::CommandPalette;
    use crate::settings::SettingsWindow;
    use crate::StageModKey;
    use glyph_ui::{PaletteEntry, SettingsPaneContent, SettingsSearchItem};

    // 1. Command Palette: `^toggle !hud` keeps Toggle commands and excludes Toggle Perf HUD.
    let mut palette = CommandPalette::new(StageModKey::Super);
    palette.open();
    palette.handle_text("^toggle !hud");
    let p_model = palette.model();
    let p_labels: Vec<&str> = p_model
        .entries
        .iter()
        .filter_map(|e| match e {
            PaletteEntry::Item { label, .. } => Some(label.as_str()),
            PaletteEntry::Header(_) => None,
        })
        .collect();
    assert!(!p_labels.is_empty());
    assert!(p_labels.iter().all(|l| l.starts_with("Toggle")));
    assert!(!p_labels.iter().any(|l| l.contains("HUD")));

    // Command Palette OR: `^reset | ^save` surfaces Reset Camera and Save Layout State.
    palette.clear_query();
    palette.handle_text("^reset | ^save");
    let or_model = palette.model();
    let or_labels: Vec<&str> = or_model
        .entries
        .iter()
        .filter_map(|e| match e {
            PaletteEntry::Item { label, .. } => Some(label.as_str()),
            PaletteEntry::Header(_) => None,
        })
        .collect();
    assert!(or_labels.contains(&"Reset Camera"));
    assert!(or_labels.contains(&"Save Layout State"));

    // 2. SettingsWindow: `dock !keybind` excludes the Toggle Dock keybind while keeping dock props.
    let cfg = StageLiveConfig::default();
    let reg = KeybindRegistry::default_for(StageModKey::Super);
    let mut win = SettingsWindow::new();
    win.open();
    win.handle_text("dock !keybind");
    let s_model = win.model(&cfg, &reg, None);
    let SettingsPaneContent::SearchResults { rows, .. } = &s_model.pane else {
        panic!("expected unified SearchResults");
    };
    assert!(!rows.is_empty());
    assert!(
        rows.iter()
            .all(|r| matches!(r, SettingsSearchItem::Property { .. })),
        "expected !keybind to exclude all keybinding rows"
    );
    assert!(rows.iter().any(|r| matches!(
        r,
        SettingsSearchItem::Property { row, .. } if row.key == "dock.width"
    )));
}
