//! Thread-local `CountingAlloc` integration gate proving **zero heap allocations** on warm
//! two-state Gotoh / Smith-Waterman alignment and `fzf` extended query sweeps across 1,000+
//! realistic Stage Command Palette and Settings candidates.

use std::alloc::{GlobalAlloc, Layout, System};
use std::cell::Cell;
use std::hint::black_box;

use glyph_host::fuzzy::{
    parse_query, CaseMode, FuzzyScratch, MatchMode, QueryMode, TermKind, MAX_DP_HAYSTACK,
};

struct CountingAlloc;

thread_local! {
    static COUNTING_ACTIVE: Cell<bool> = const { Cell::new(false) };
    static THREAD_ALLOCS: Cell<usize> = const { Cell::new(0) };
}

// SAFETY: Delegates every allocation, deallocation, and reallocation directly to
// `std::alloc::System` with identical pointer/layout invariants while incrementing a
// thread-local allocation counter whenever `COUNTING_ACTIVE` is enabled on this thread.
unsafe impl GlobalAlloc for CountingAlloc {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        COUNTING_ACTIVE.with(|active| {
            if active.get() {
                THREAD_ALLOCS.with(|n| n.set(n.get().saturating_add(1)));
            }
        });
        // SAFETY: Forwarded directly to `System.alloc` with caller-supplied `layout`.
        unsafe { System.alloc(layout) }
    }

    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        // SAFETY: Forwarded directly to `System.dealloc` for memory allocated by `System`.
        unsafe { System.dealloc(ptr, layout) }
    }

    unsafe fn alloc_zeroed(&self, layout: Layout) -> *mut u8 {
        COUNTING_ACTIVE.with(|active| {
            if active.get() {
                THREAD_ALLOCS.with(|n| n.set(n.get().saturating_add(1)));
            }
        });
        // SAFETY: Forwarded directly to `System.alloc_zeroed` with caller-supplied `layout`.
        unsafe { System.alloc_zeroed(layout) }
    }

    unsafe fn realloc(&self, ptr: *mut u8, layout: Layout, new_size: usize) -> *mut u8 {
        COUNTING_ACTIVE.with(|active| {
            if active.get() {
                THREAD_ALLOCS.with(|n| n.set(n.get().saturating_add(1)));
            }
        });
        // SAFETY: Forwarded directly to `System.realloc` with caller-supplied `ptr`/`layout`/`new_size`.
        unsafe { System.realloc(ptr, layout, new_size) }
    }
}

#[global_allocator]
static GLOBAL: CountingAlloc = CountingAlloc;

fn measure_allocs<R>(f: impl FnOnce() -> R) -> (R, usize) {
    THREAD_ALLOCS.with(|n| n.set(0));
    COUNTING_ACTIVE.with(|a| a.set(true));
    let res = f();
    COUNTING_ACTIVE.with(|a| a.set(false));
    let count = THREAD_ALLOCS.with(Cell::get);
    (res, count)
}

fn assert_zero_allocs<R>(label: &str, f: impl FnOnce() -> R) -> R {
    let (res, count) = measure_allocs(f);
    assert_eq!(
        count, 0,
        "zero-alloc gate violated in '{label}': observed {count} heap allocation(s)"
    );
    res
}

struct SampleCandidate {
    label: String,
    key: String,
    value: String,
    category: &'static str,
    description: String,
    extra_blob: Option<String>,
}

/// Build 1,200 deterministic realistic Stage palette/settings/code-path candidates (including
/// camelCase, path-separated, and Unicode labels).
fn build_corpus() -> Vec<SampleCandidate> {
    const PREFIXES: &[&str] = &[
        "Toggle",
        "Open",
        "Reset",
        "Split",
        "Focus",
        "Cycle",
        "Launch",
        "Save",
        "Configure",
        "Inspect",
    ];
    const NOUNS: &[&str] = &[
        "Perf HUD",
        "Dock Sidebar",
        "Minimap Overlay",
        "3D Perspective",
        "Terminal Column",
        "Camera Framing",
        "Font Weight",
        "Theme Accent",
        "Workspace Grid",
        "Café Palette",
        "NavigationMode",
        "KeybindRegistry",
    ];
    const CATEGORIES: &[&str] = &[
        "Fleet & Terminals",
        "Windows & Layout",
        "View & Workspaces",
        "Repos & Docs",
        "Apps & Stage",
    ];
    const TAGS: &[&str] = &["keybindings", "colors", "fonts", "geometry", "behavior"];
    const PATHS: &[&str] = &[
        "crates/glyph-host/src/fuzzy/gotoh.rs",
        "crates/glyph-host/src/palette/resolve.rs",
        "crates/glyph-host/src/settings/model.rs",
        "crates/glyph-ui/src/chrome/perf_hud.rs",
        "crates/glyph-layout/src/repo/walk.rs",
    ];

    let mut out = Vec::with_capacity(1_200);
    for idx in 0..1_200usize {
        let p = PREFIXES[idx % PREFIXES.len()];
        let n = NOUNS[(idx / PREFIXES.len()) % NOUNS.len()];
        let cat = CATEGORIES[idx % CATEGORIES.len()];
        let tag = TAGS[idx % TAGS.len()];
        let path = PATHS[idx % PATHS.len()];
        let label = format!("{p} {n} #{idx:04}");
        let key = format!("{tag}.{}_{idx:04}", n.to_lowercase().replace(' ', "_"));
        let value = format!("{}px", 120 + (idx % 300));
        let description =
            format!("Adjust {n} behavior and visual framing ({path}) for workspace slot {idx:04}");
        let extra_blob = (idx % 3 == 0).then(|| format!("browser terminal repo {path} {tag}"));
        out.push(SampleCandidate {
            label,
            key,
            value,
            category: cat,
            description,
            extra_blob,
        });
    }
    out
}

#[test]
fn zero_alloc_warm_gotoh_dp_sweep_across_1200_candidates() {
    let corpus = build_corpus();
    assert_eq!(corpus.len(), 1_200);

    let mut scratch = FuzzyScratch::new();
    let mut positions = Vec::with_capacity(64);
    let needles = [
        ("tph", CaseMode::Insensitive),
        ("dsw", CaseMode::Smart),
        ("NavMod", CaseMode::Smart),
        ("café", CaseMode::Insensitive),
        ("gotoh.rs", CaseMode::Sensitive),
        ("fuzzy_gotoh", CaseMode::Insensitive),
    ];

    // Warm up scratch and positions buffer once across the full corpus.
    for &(needle, mode) in &needles {
        for cand in &corpus {
            let _ = scratch.score(needle, &cand.label, mode);
            let _ = scratch.match_indices_into(needle, &cand.description, mode, &mut positions);
        }
    }

    // Warm score-only sweep: 1,200 candidates x 6 needles = 7,200 Gotoh evaluations -> 0 allocs.
    let hits = assert_zero_allocs("gotoh_score_only_7200_evals", || {
        let mut count = 0usize;
        for &(needle, mode) in &needles {
            for cand in &corpus {
                if let Some(s) = scratch.score(needle, &cand.label, mode) {
                    black_box(s);
                    count += 1;
                }
            }
        }
        count
    });
    assert!(
        hits > 100,
        "expected realistic hits across corpus, got {hits}"
    );

    // Warm match-with-positions sweep reusing `positions`: 0 heap allocations.
    let pos_hits = assert_zero_allocs("gotoh_match_indices_into_1200_evals", || {
        let mut count = 0usize;
        for cand in &corpus {
            if let Some(s) = scratch.match_indices_into(
                "gotoh",
                &cand.description,
                CaseMode::Insensitive,
                &mut positions,
            ) {
                debug_assert_eq!(positions.len(), 5);
                black_box((s, positions[0]));
                count += 1;
            }
        }
        count
    });
    assert!(pos_hits >= 240, "expected >=240 gotoh hits, got {pos_hits}");
}

#[test]
fn zero_alloc_warm_fzf_extended_query_sweep_across_1200_candidates() {
    let corpus = build_corpus();
    let mut scratch = FuzzyScratch::new();

    let queries = [
        ("toggle dock", QueryMode::Fuzzy, CaseMode::Insensitive),
        ("^toggle !hud", QueryMode::Fuzzy, CaseMode::Insensitive),
        (
            "'minimap | 'perspective !0005$",
            QueryMode::Fuzzy,
            CaseMode::Insensitive,
        ),
        (
            "^open 'café' | ^reset !camera",
            QueryMode::Fuzzy,
            CaseMode::Insensitive,
        ),
        (
            "!'zzz !^launch 'sidebar",
            QueryMode::Fuzzy,
            CaseMode::Insensitive,
        ),
        (
            r"Perf\ HUD | Dock\ Sidebar",
            QueryMode::Fuzzy,
            CaseMode::Insensitive,
        ),
        ("toggle 'dsw !hud$", QueryMode::Exact, CaseMode::Smart),
    ];

    // Warm up query + DP buffers once on all queries & candidates.
    for &(q, qm, cm) in &queries {
        scratch.prepare_query(q, qm, cm);
        for cand in &corpus {
            let _ = scratch.score_prepared_line(&cand.label);
        }
    }

    // 1. Prepared-query warm sweep across 1,200 candidates x 7 queries = 8,400 evals -> 0 allocs.
    let prepared_hits = assert_zero_allocs("fzf_prepared_line_sweep_8400_evals", || {
        let mut total_hits = 0usize;
        for &(q, qm, cm) in &queries {
            scratch.prepare_query(q, qm, cm);
            for cand in &corpus {
                if let Some(s) = scratch.score_prepared_line(&cand.label) {
                    black_box(s);
                    total_hits += 1;
                }
            }
        }
        total_hits
    });
    assert!(
        prepared_hits > 500,
        "expected >500 hits, got {prepared_hits}"
    );

    // 2. Un-prepared rotating `score_query` calls (re-parsing query strings in-place) -> 0 allocs.
    let rotating_hits = assert_zero_allocs("fzf_unprepared_rotating_query_1200_evals", || {
        let mut total_hits = 0usize;
        for (i, cand) in corpus.iter().enumerate() {
            let (q, qm, cm) = queries[i % queries.len()];
            if let Some(s) = scratch.score_query(q, &cand.label, qm, cm) {
                black_box(s);
                total_hits += 1;
            }
        }
        total_hits
    });
    assert!(
        rotating_hits > 50,
        "expected >50 rotating hits, got {rotating_hits}"
    );
}

#[test]
fn zero_alloc_warm_multi_field_and_palette_catalog_sweeps_across_1200_candidates() {
    let corpus = build_corpus();
    let mut scratch = FuzzyScratch::new();

    let field_queries = [
        "dock width",
        "^toggle !hud",
        "minimap | framing !legacy",
        "'gotoh.rs !^launch",
        "café | !behavior",
    ];

    // Warm up scratch across multi-field and catalog scorers.
    for &q in &field_queries {
        scratch.prepare_query(q, QueryMode::Fuzzy, CaseMode::Insensitive);
        for cand in &corpus {
            let fields = [
                (cand.label.as_str(), 600, MatchMode::Fuzzy),
                (cand.key.as_str(), 540, MatchMode::Fuzzy),
                (cand.value.as_str(), 260, MatchMode::Fuzzy),
                (cand.description.as_str(), 160, MatchMode::Substring),
                (cand.category, 220, MatchMode::CategoryPrefix),
            ];
            let _ = scratch.score_prepared_fields(&fields);
            let _ = scratch.score_prepared_catalog(
                &cand.label,
                cand.category,
                cand.extra_blob.as_deref(),
            );
        }
    }

    // Warm multi-field Settings sweep (1,200 candidates x 5 queries = 6,000 multi-field evals -> 0 allocs).
    let field_hits = assert_zero_allocs("settings_multi_field_6000_evals", || {
        let mut count = 0usize;
        for &q in &field_queries {
            scratch.prepare_query(q, QueryMode::Fuzzy, CaseMode::Insensitive);
            for cand in &corpus {
                let fields = [
                    (cand.label.as_str(), 600, MatchMode::Fuzzy),
                    (cand.key.as_str(), 540, MatchMode::Fuzzy),
                    (cand.value.as_str(), 260, MatchMode::Fuzzy),
                    (cand.description.as_str(), 160, MatchMode::Substring),
                    (cand.category, 220, MatchMode::CategoryPrefix),
                ];
                if let Some(s) = scratch.score_prepared_fields(&fields) {
                    black_box(s);
                    count += 1;
                }
            }
        }
        count
    });
    assert!(
        field_hits > 500,
        "expected >500 field hits, got {field_hits}"
    );

    // Warm Command Palette catalog sweep (1,200 candidates x 5 queries = 6,000 catalog evals -> 0 allocs).
    let catalog_hits = assert_zero_allocs("palette_catalog_6000_evals", || {
        let mut count = 0usize;
        for &q in &field_queries {
            scratch.prepare_query(q, QueryMode::Fuzzy, CaseMode::Insensitive);
            for cand in &corpus {
                if let Some(s) = scratch.score_prepared_catalog(
                    &cand.label,
                    cand.category,
                    cand.extra_blob.as_deref(),
                ) {
                    black_box(s);
                    count += 1;
                }
            }
        }
        count
    });
    assert!(
        catalog_hits > 500,
        "expected >500 catalog hits, got {catalog_hits}"
    );
}

#[test]
fn fzf_operators_ranking_unicode_and_edge_cases_work_end_to_end() {
    let mut scratch = FuzzyScratch::new();

    // Verify parsed AST structure for full operator matrix.
    let parsed = parse_query(
        "'exact ^prefix suffix$ ^whole$ !neg !'invf !^npre !nsuf$ a | b",
        QueryMode::Fuzzy,
    );
    assert_eq!(parsed.term_sets.len(), 9);
    assert_eq!(parsed.term_sets[0][0].kind, TermKind::Exact);
    assert_eq!(parsed.term_sets[1][0].kind, TermKind::Prefix);
    assert_eq!(parsed.term_sets[2][0].kind, TermKind::Suffix);
    assert_eq!(parsed.term_sets[3][0].kind, TermKind::Whole);
    assert!(parsed.term_sets[4][0].negate && parsed.term_sets[4][0].kind == TermKind::Exact);
    assert!(parsed.term_sets[5][0].negate && parsed.term_sets[5][0].kind == TermKind::Fuzzy);
    assert!(parsed.term_sets[6][0].negate && parsed.term_sets[6][0].kind == TermKind::Prefix);
    assert!(parsed.term_sets[7][0].negate && parsed.term_sets[7][0].kind == TermKind::Suffix);
    assert_eq!(parsed.term_sets[8].len(), 2);

    // Multi-field negation rejects when ANY field matches the negated term.
    let fields = [
        ("Dock Sidebar Width", 600, MatchMode::Fuzzy),
        ("dock.width", 540, MatchMode::Fuzzy),
        ("Sidebar width in logical pixels", 160, MatchMode::Substring),
    ];
    assert!(scratch.score_fields("dock !pixels", &fields).is_none());
    assert!(scratch.score_fields("dock !^dock.", &fields).is_none());
    assert!(scratch.score_fields("dock !pixels$", &fields).is_none());
    assert!(scratch.score_fields("dock !'dsw", &fields).is_none());
    assert!(scratch.score_fields("dock !minimap", &fields).is_some());

    // Multi-field OR accepts when either branch matches.
    assert!(scratch.score_fields("minimap | pixels", &fields).is_some());
    assert!(scratch.score_fields("alpha | beta", &fields).is_none());

    // Empty query and empty haystack edge cases.
    assert_eq!(
        scratch.score_query("", "anything", QueryMode::Fuzzy, CaseMode::Insensitive),
        Some(0)
    );
    assert_eq!(
        scratch.score_query("abc", "", QueryMode::Fuzzy, CaseMode::Insensitive),
        None
    );
    assert_eq!(
        scratch.score_query("!abc", "", QueryMode::Fuzzy, CaseMode::Insensitive),
        Some(0)
    );

    // Wide-window greedy fallback stays zero-alloc even above MAX_DP_HAYSTACK.
    let mut wide = String::with_capacity(MAX_DP_HAYSTACK + 256);
    wide.push('a');
    for _ in 0..(MAX_DP_HAYSTACK + 64) {
        wide.push('z');
    }
    wide.push_str("/abc");
    let _ = scratch.score("abc", &wide, CaseMode::Insensitive);
    let score = assert_zero_allocs("wide_window_greedy_fallback", || {
        scratch.score("abc", &wide, CaseMode::Insensitive)
    });
    assert!(score.is_some());
}
