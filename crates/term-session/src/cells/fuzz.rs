//! Deterministic fuzz harness for the `CELLS` path inside a session: `decode_cells` ->
//! [`CellsState::decode`] -> [`CellsState::apply`] onto a [`Screen`], plus `re_resolve_theme`,
//! `on_lagged`, `on_repaint_failed`, `reset` and a disconnect clear, in random order.
//!
//! Every step checks the screen's invariants (sizes, cluster and link indexes, sorted spans,
//! cursor bounds), that every row whose cells changed got a fresh `row_gen`, that `Applied.changed`
//! is set whenever anything a reader sees changed, that the fill delta covers every changed cell
//! (what selection relies on), and compares the visible text and soft-wrap flags against an
//! independent reference model of the grid built from the accepted frames.
//!
//! Default iteration counts keep `cargo test` quick; set `CELLS_FUZZ_ITERS` (sequences) and
//! `CELLS_FUZZ_SEED` for a long run, in release:
//! `CELLS_FUZZ_ITERS=200000 cargo test --release -p term-session cells::fuzz -- --nocapture`.

use super::*;
use crate::session::clear_screen_cells;
use std::panic::{catch_unwind, AssertUnwindSafe};
use std::time::{Duration, Instant};
use termd_client::cells::{cell_attrs, encode_cells_payload, WireRow};

#[path = "../../../termd-client/tests/support/cells_gen.rs"]
pub(crate) mod gen;
pub(crate) use gen::{env_u64, gen_frame, mutate, Rng};

/// Reference model: the text and width a reader should see in each cell, the soft-wrap flags and
/// the hyperlink spans (by URI), built from accepted frames with no code shared with `cells.rs`.
#[derive(Clone)]
struct RefGrid {
    cols: u16,
    rows: u16,
    text: Vec<String>,
    width: Vec<u8>,
    wrapped: Vec<bool>,
    /// (row, start, end, uri)
    spans: Vec<(u16, u16, u16, String)>,
}

impl RefGrid {
    fn new(cols: u16, rows: u16) -> Self {
        let n = usize::from(cols) * usize::from(rows);
        Self {
            cols,
            rows,
            text: vec![String::new(); n],
            width: vec![1; n],
            wrapped: vec![false; usize::from(rows)],
            spans: Vec::new(),
        }
    }

    fn write_row(&mut self, f: &CellsFrame, row: &WireRow) {
        let cols = usize::from(self.cols);
        let base = usize::from(row.row_y) * cols;
        for x in 0..cols {
            let (t, w) = match row.cells.get(x) {
                None => (String::new(), 1),
                Some(wc) => {
                    let st = f.styles[usize::from(wc.style_idx)];
                    let t = if wc.content == 0 || st.attrs & cell_attrs::CONCEAL != 0 {
                        String::new()
                    } else if wc.content < CELLS_CLUSTER_BASE {
                        char::from_u32(wc.content).unwrap().to_string()
                    } else {
                        f.clusters[(wc.content - CELLS_CLUSTER_BASE) as usize].clone()
                    };
                    (t, wc.width)
                }
            };
            self.text[base + x] = t;
            self.width[base + x] = w;
        }
        self.wrapped[usize::from(row.row_y)] = row.is_soft_wrapped();
        self.spans.retain(|s| s.0 != row.row_y);
    }

    fn apply(&mut self, f: &CellsFrame) {
        let h = &f.header;
        if h.is_full() {
            *self = RefGrid::new(h.cols, h.rows);
        }
        if let Some(s) = f.scroll {
            let cols = usize::from(self.cols);
            let old_text = self.text.clone();
            let old_width = self.width.clone();
            let old_wrapped = self.wrapped.clone();
            for r in s.top..s.bottom {
                let src = i32::from(r) - i32::from(s.delta);
                let dst = usize::from(r) * cols;
                if src >= i32::from(s.top) && src < i32::from(s.bottom) {
                    let srcb = src as usize * cols;
                    self.text[dst..dst + cols].clone_from_slice(&old_text[srcb..srcb + cols]);
                    self.width[dst..dst + cols].copy_from_slice(&old_width[srcb..srcb + cols]);
                    self.wrapped[usize::from(r)] = old_wrapped[src as usize];
                } else {
                    for i in dst..dst + cols {
                        self.text[i].clear();
                        self.width[i] = 1;
                    }
                    self.wrapped[usize::from(r)] = false;
                }
            }
            self.spans.retain_mut(|sp| {
                if sp.0 < s.top || sp.0 >= s.bottom {
                    return true;
                }
                let m = i32::from(sp.0) + i32::from(s.delta);
                if m < i32::from(s.top) || m >= i32::from(s.bottom) {
                    return false;
                }
                sp.0 = m as u16;
                true
            });
        }
        for row in &f.rows {
            self.write_row(f, row);
        }
        if let Some(l) = &f.hyperlinks {
            for sp in &l.spans {
                self.spans.push((
                    sp.row,
                    sp.start_col,
                    sp.end_col,
                    l.uris[usize::from(sp.uri_idx)].clone(),
                ));
            }
        }
        self.spans.sort_by_key(|a| (a.0, a.1));
    }
}

/// Everything a reader of `screen` could see, for before/after comparison.
#[derive(Clone)]
struct Snap {
    cols: u16,
    rows: u16,
    cells: Vec<Cell>,
    styles: Vec<StyleEntry>,
    text: Vec<String>,
    wrapped: Vec<bool>,
    cursor: Cursor,
    links: Vec<(u16, u16, u16, String)>,
    defaults: (u32, u32, u32),
    generation: u64,
}

fn snap(s: &Screen) -> Snap {
    Snap {
        cols: s.cols,
        rows: s.rows,
        cells: s.cells.clone(),
        styles: s.styles.clone(),
        text: s
            .cells
            .iter()
            .map(|c| s.content_str(c).into_owned())
            .collect(),
        wrapped: s.wrapped.clone(),
        cursor: s.cursor,
        links: s
            .link_spans
            .iter()
            .map(|sp| {
                (
                    sp.row,
                    sp.start_col,
                    sp.end_col,
                    s.hyperlinks
                        .get(sp.link_id as usize)
                        .cloned()
                        .unwrap_or_else(|| "<dangling>".into()),
                )
            })
            .collect(),
        defaults: (s.default_fg, s.default_bg, s.cursor_color),
        generation: s.generation,
    }
}

#[inline]
fn snap_resolved_style(styles: &[StyleEntry], idx: u16, fallback_fg: u32) -> (u32, u32, u32, u16) {
    let st = styles
        .get(usize::from(idx))
        .copied()
        .unwrap_or_else(|| StyleEntry::blank(fallback_fg));
    (st.fg, st.bg, st.ul, st.attrs)
}

/// The screen invariants every consumer (renderer, selection, link lookup, `sync_screen_into`)
/// relies on.
pub(crate) fn check_screen(s: &Screen) -> Result<(), String> {
    let n = usize::from(s.cols) * usize::from(s.rows);
    if s.cells.len() != n {
        return Err(format!(
            "cells.len() {} != {}x{}",
            s.cells.len(),
            s.cols,
            s.rows
        ));
    }
    if s.styles.is_empty() {
        return Err("styles table is empty".into());
    }
    if s.row_gen.len() != usize::from(s.rows) || s.wrapped.len() != usize::from(s.rows) {
        return Err(format!(
            "row_gen {} / wrapped {} for {} rows",
            s.row_gen.len(),
            s.wrapped.len(),
            s.rows
        ));
    }
    if let Some((r, g)) = s
        .row_gen
        .iter()
        .enumerate()
        .find(|(_, &g)| g > s.generation)
    {
        return Err(format!("row_gen[{r}] = {g} > generation {}", s.generation));
    }
    for (i, c) in s.cells.iter().enumerate() {
        if usize::from(c.style) >= s.styles.len() {
            return Err(format!(
                "cell {i} style index {} >= {} styles",
                c.style,
                s.styles.len()
            ));
        }
        if c.content >= CLUSTER_BASE {
            let idx = (c.content - CLUSTER_BASE) as usize;
            if idx >= s.clusters.len() {
                return Err(format!(
                    "cell {i} cluster index {idx} >= {} clusters",
                    s.clusters.len()
                ));
            }
        } else if c.content != 0 && char::from_u32(c.content).is_none() {
            return Err(format!("cell {i} content {:#x} not a scalar", c.content));
        }
        if c.width > 2 {
            return Err(format!("cell {i} width {}", c.width));
        }
    }
    let mut prev: Option<LinkSpan> = None;
    for sp in &s.link_spans {
        if sp.row >= s.rows || sp.start_col >= sp.end_col || sp.end_col > s.cols {
            return Err(format!(
                "link span {sp:?} out of bounds for {}x{}",
                s.cols, s.rows
            ));
        }
        if sp.link_id as usize >= s.hyperlinks.len() {
            return Err(format!(
                "link span {sp:?} link_id >= {} hyperlinks",
                s.hyperlinks.len()
            ));
        }
        if let Some(p) = prev {
            if (sp.row, sp.start_col) < (p.row, p.end_col) {
                return Err(format!(
                    "link spans unsorted or overlapping: {p:?} then {sp:?}"
                ));
            }
        }
        prev = Some(*sp);
    }
    if s.cursor.visible && (s.cursor.col >= s.cols || s.cursor.row >= s.rows) {
        return Err(format!(
            "visible cursor {:?} outside {}x{}",
            s.cursor, s.cols, s.rows
        ));
    }
    Ok(())
}

/// Every cell that differs between `before` and `after` (after undoing a whole-screen scroll) lies
/// inside `rewritten_cols` (selection invalidation relies on this).
#[expect(
    clippy::too_many_arguments,
    reason = "fuzz invariant checker compares before snapshot against after Screen"
)]
pub(crate) fn check_fill_covers(
    before_cols: u16,
    before_rows: u16,
    before: &[Cell],
    before_styles: &[StyleEntry],
    before_default_fg: u32,
    before_text: &[String],
    after: &Screen,
    fill: &ScreenFillDelta,
) -> Result<(), String> {
    if fill.resized {
        return Ok(());
    }
    if (before_cols, before_rows) != (after.cols, after.rows) {
        return Err(format!(
            "size changed {before_cols}x{before_rows} -> {}x{} without `resized`",
            after.cols, after.rows
        ));
    }
    if fill.rewritten_cols.len() > usize::from(after.rows) {
        return Err(format!(
            "rewritten_cols has {} rows for a {}-row screen",
            fill.rewritten_cols.len(),
            after.rows
        ));
    }
    if let Some(&(lo, hi)) = fill
        .rewritten_cols
        .iter()
        .find(|&&(lo, hi)| lo < hi && hi > after.cols)
    {
        return Err(format!(
            "rewritten span ({lo},{hi}) past {} cols",
            after.cols
        ));
    }
    let cols = usize::from(after.cols);
    let shift = if fill.within_margins {
        0
    } else {
        fill.scrolled_top as usize
    };
    for r in 0..usize::from(after.rows) {
        let src = r + shift;
        if src >= usize::from(after.rows) {
            continue;
        }
        let (lo, hi) = fill.rewritten_cols.get(r).copied().unwrap_or((0, 0));
        for c in 0..cols {
            let (b, a) = (&before[src * cols + c], &after.cells[r * cols + c]);
            let bs = snap_resolved_style(before_styles, b.style, before_default_fg);
            let as_ = snap_resolved_style(&after.styles, a.style, after.default_fg);
            let differs = b != a
                || bs != as_
                || before_text
                    .get(src * cols + c)
                    .is_some_and(|t| *t != after.content_str(a));
            if differs && !(usize::from(lo) <= c && c < usize::from(hi)) {
                return Err(format!(
                    "cell ({c},{r}) changed outside rewritten_cols {:?} (scrolled_top {}, \
                     within_margins {})",
                    fill.rewritten_cols.get(r),
                    fill.scrolled_top,
                    fill.within_margins
                ));
            }
        }
    }
    Ok(())
}

fn check_against_ref(s: &Screen, r: &RefGrid) -> Result<(), String> {
    if (s.cols, s.rows) != (r.cols, r.rows) {
        return Err(format!(
            "screen {}x{} vs reference {}x{}",
            s.cols, s.rows, r.cols, r.rows
        ));
    }
    for (i, c) in s.cells.iter().enumerate() {
        let got = s.content_str(c);
        let want = &r.text[i];
        let fallback_ok = want.chars().count() > 1
            && got.chars().count() == 1
            && want.chars().next() == got.chars().next();
        if got != want.as_str() && !fallback_ok {
            return Err(format!(
                "cell ({},{}) shows {got:?}, reference {want:?}",
                i % usize::from(s.cols),
                i / usize::from(s.cols)
            ));
        }
        if c.width != r.width[i] {
            return Err(format!(
                "cell ({},{}) width {} vs reference {}",
                i % usize::from(s.cols),
                i / usize::from(s.cols),
                c.width,
                r.width[i]
            ));
        }
    }
    if s.wrapped != r.wrapped {
        return Err("soft-wrap flags differ from reference".into());
    }
    let links: Vec<_> = s
        .link_spans
        .iter()
        .map(|sp| {
            (
                sp.row,
                sp.start_col,
                sp.end_col,
                s.hyperlinks
                    .get(sp.link_id as usize)
                    .cloned()
                    .unwrap_or_default(),
            )
        })
        .collect();
    if links != r.spans {
        return Err(format!(
            "link spans differ from reference: got {links:?}, want {:?}",
            r.spans
        ));
    }
    Ok(())
}

fn themes() -> Vec<Theme> {
    let mut odd = Theme {
        fg: rgb(0x11, 0x22, 0x33),
        bg: rgb(0x44, 0x55, 0x66),
        cursor: rgb(0x77, 0x88, 0x99),
        bold_is_bright: true,
        ..Theme::default()
    };
    odd.palette[1] = rgb(0xa1, 0x01, 0x01);
    vec![Theme::default(), odd]
}

const SIZES: &[(u16, u16)] = &[
    (1, 1),
    (2, 1),
    (1, 3),
    (3, 2),
    (8, 4),
    (13, 7),
    (80, 24),
    (40, 2),
];

/// One fuzz sequence; `Err` names the first violated check.
fn run_sequence(
    seed: u64,
    steps: usize,
    small_limits: bool,
    stats: &mut Stats,
) -> Result<(), String> {
    let mut rng = Rng::new(seed);
    let ths = themes();
    let mut state = CellsState::new(&ths[0]);
    if small_limits {
        state.cluster_limit = rng.range(2, 16) as usize;
        state.cluster_compact_min = rng.range(1, state.cluster_limit as u64) as usize;
    }
    let mut screen = Screen::new(80, 24);
    let mut refg: Option<RefGrid> = None;
    let (mut cols, mut rows) = *rng.pick(SIZES);
    let mut seq = 0u64;
    let mut last_good: Vec<u8> = Vec::new();
    for step in 0..steps {
        let before = snap(&screen);
        let mut next_id = state.last_frame_id.unwrap_or(0);
        let action = rng.below(100);
        if action < 3 {
            let t = rng.pick(&ths).clone();
            let fill = state.re_resolve_theme(&t, &mut screen);
            check_screen(&screen).map_err(|e| format!("step {step} theme: {e}"))?;
            if let Some(fill) = fill {
                check_fill_covers(
                    before.cols,
                    before.rows,
                    &before.cells,
                    &before.styles,
                    before.defaults.0,
                    &before.text,
                    &screen,
                    &fill,
                )
                .map_err(|e| format!("step {step} theme fill: {e}"))?;
            } else if screen.cells != before.cells
                || screen.cells.iter().zip(&before.cells).any(|(a, b)| {
                    snap_resolved_style(&screen.styles, a.style, screen.default_fg)
                        != snap_resolved_style(&before.styles, b.style, before.defaults.0)
                })
            {
                return Err(format!(
                    "step {step}: theme changed cells but returned no fill"
                ));
            }
            continue;
        } else if action < 5 {
            state.on_lagged();
            stats.control += 1;
            continue;
        } else if action < 6 {
            state.on_repaint_failed();
            stats.control += 1;
            continue;
        } else if action < 7 {
            // `clear_on_leave_live`.
            state.reset();
            clear_screen_cells(&mut screen);
            refg = None;
            stats.control += 1;
            continue;
        }
        let payload: Vec<u8> = if action < 60 && refg.is_some() {
            // In-order delta at the mirror's size.
            next_id = next_id.wrapping_add(1).max(1);
            seq += rng.range(1, 100);
            let f = gen_frame(&mut rng, cols, rows, false, next_id, seq);
            encode_cells_payload(&f).map_err(|e| format!("generator made an invalid delta: {e}"))?
        } else if action < 75 || refg.is_none() && action < 80 {
            if rng.chance(1, 3) {
                (cols, rows) = *rng.pick(SIZES);
                if rng.chance(1, 4) {
                    cols = rng.range(1, 200) as u16;
                    rows = rng.range(1, 60) as u16;
                }
            }
            seq += rng.range(1, 100);
            let f = gen_frame(&mut rng, cols, rows, true, 1, seq);
            encode_cells_payload(&f).map_err(|e| format!("generator made an invalid FULL: {e}"))?
        } else if action < 82 {
            // Out-of-order delta (gap, repeat, stale, wrapped id).
            let id = match rng.below(4) {
                0 => next_id.wrapping_add(rng.range(2, 5)),
                1 => next_id.max(1),
                2 => next_id.saturating_sub(rng.range(0, 3)).max(1),
                _ => u64::MAX,
            };
            let f = gen_frame(&mut rng, cols, rows, false, id, seq);
            encode_cells_payload(&f).unwrap()
        } else if action < 86 {
            // A delta at another size.
            let (c2, r2) = *rng.pick(SIZES);
            let f = gen_frame(&mut rng, c2, r2, false, next_id.wrapping_add(1).max(1), seq);
            encode_cells_payload(&f).unwrap()
        } else if action < 97 {
            // A mutated valid frame (maybe still valid).
            let full = rng.chance(1, 3) || refg.is_none();
            let id = if full {
                1
            } else {
                next_id.wrapping_add(1).max(1)
            };
            let f = gen_frame(&mut rng, cols, rows, full, id, seq);
            let mut b = encode_cells_payload(&f).unwrap();
            mutate(&mut rng, &mut b, &last_good);
            b
        } else {
            let n = rng.below(96) as usize;
            (0..n).map(|_| rng.next() as u8).collect()
        };
        stats.frames += 1;
        let t0 = Instant::now();
        let step_res: Result<(), String> = match state.decode("fuzz", &payload) {
            Ok(frame) => {
                stats.decoded += 1;
                let accepted_frame = frame.clone();
                let res = state.apply("fuzz", frame, &mut screen);
                if let CellsStep::Applied(ap) = &res {
                    stats.applied += 1;
                    let h = accepted_frame.header;
                    // Safety of the acceptance policy: a delta applies only on top of a FULL at
                    // the same size with the next frame_id.
                    if !h.is_full() {
                        match &refg {
                            Some(r) if (r.cols, r.rows) == (h.cols, h.rows) => {}
                            _ => {
                                return Err(format!(
                                    "step {step}: delta {}x{} id {} applied without a FULL at \
                                     its size",
                                    h.cols, h.rows, h.frame_id
                                ))
                            }
                        }
                    } else {
                        (cols, rows) = (h.cols, h.rows);
                    }
                    refg.get_or_insert_with(|| RefGrid::new(h.cols, h.rows))
                        .apply(&accepted_frame);
                    last_good.clone_from(&payload);
                    check_screen(&screen).map_err(|e| format!("step {step}: {e}"))?;
                    check_against_ref(&screen, refg.as_ref().unwrap())
                        .map_err(|e| format!("step {step}: {e}"))?;
                    check_fill_covers(
                        before.cols,
                        before.rows,
                        &before.cells,
                        &before.styles,
                        before.defaults.0,
                        &before.text,
                        &screen,
                        &ap.fill,
                    )
                    .map_err(|e| format!("step {step} fill: {e}"))?;
                    let after = snap(&screen);
                    let any_resolved_style_diff = (after.cols, after.rows)
                        == (before.cols, before.rows)
                        && after.cells.iter().zip(&before.cells).any(|(a, b)| {
                            snap_resolved_style(&after.styles, a.style, after.defaults.0)
                                != snap_resolved_style(&before.styles, b.style, before.defaults.0)
                        });
                    let visible_change = after.cells != before.cells
                        || any_resolved_style_diff
                        || after.text != before.text
                        || after.wrapped != before.wrapped
                        || after.cursor != before.cursor
                        || after.links != before.links
                        || after.defaults != before.defaults
                        || (after.cols, after.rows) != (before.cols, before.rows);
                    if visible_change && !ap.changed && !ap.fill.resized {
                        return Err(format!(
                            "step {step}: the screen changed but Applied.changed is false"
                        ));
                    }
                    if visible_change && screen.generation <= before.generation {
                        return Err(format!("step {step}: screen changed, generation did not"));
                    }
                    if (after.cols, after.rows) == (before.cols, before.rows) {
                        let c = usize::from(after.cols);
                        for r in 0..usize::from(after.rows) {
                            let row_changed = after.cells[r * c..(r + 1) * c]
                                != before.cells[r * c..(r + 1) * c]
                                || after.cells[r * c..(r + 1) * c]
                                    .iter()
                                    .zip(&before.cells[r * c..(r + 1) * c])
                                    .any(|(a, b)| {
                                        snap_resolved_style(
                                            &after.styles,
                                            a.style,
                                            after.defaults.0,
                                        ) != snap_resolved_style(
                                            &before.styles,
                                            b.style,
                                            before.defaults.0,
                                        )
                                    })
                                || after.text[r * c..(r + 1) * c]
                                    != before.text[r * c..(r + 1) * c]
                                || after.wrapped[r] != before.wrapped[r];
                            if row_changed && screen.row_gen[r] <= before.generation {
                                return Err(format!(
                                    "step {step}: row {r} changed but row_gen {} <= generation \
                                     before {}",
                                    screen.row_gen[r], before.generation
                                ));
                            }
                        }
                    }
                }
                Ok(())
            }
            Err(_) => Ok(()),
        };
        step_res?;
        let dt = t0.elapsed();
        if dt > stats.slowest {
            stats.slowest = dt;
        }
        // A bound on a hang, not on speed: the slowest frame measured is 15.5 ms in release, and
        // a debug build on a loaded machine can take many times that.
        if dt > Duration::from_secs(10) {
            return Err(format!("step {step}: one frame took {dt:?}"));
        }
    }
    Ok(())
}

#[derive(Default)]
struct Stats {
    frames: u64,
    decoded: u64,
    applied: u64,
    control: u64,
    slowest: Duration,
}

/// The harness. Each sequence runs under `catch_unwind`, so one run reports every distinct
/// failure site (deduplicated by message prefix) with the seed that reproduces it.
#[test]
fn fuzz_cells_sequences_keep_screen_invariants() {
    let iters = env_u64("CELLS_FUZZ_ITERS", 300);
    let base = env_u64("CELLS_FUZZ_SEED", 0x5eed_c311);
    let steps = env_u64("CELLS_FUZZ_STEPS", 40) as usize;
    let budget = Duration::from_secs(env_u64("CELLS_FUZZ_SECS", 240));
    let start = Instant::now();
    let mut stats = Stats::default();
    let mut failures: Vec<(String, u64, bool)> = Vec::new();
    let prev_hook = std::panic::take_hook();
    std::panic::set_hook(Box::new(|_| {}));
    let mut ran = 0u64;
    for i in 0..iters {
        if start.elapsed() > budget {
            break;
        }
        let seed = base.wrapping_add(i.wrapping_mul(0x9e37_79b9));
        let small = i % 2 == 1;
        let res = catch_unwind(AssertUnwindSafe(|| {
            run_sequence(seed, steps, small, &mut stats)
        }));
        ran += 1;
        let msg = match res {
            Ok(Ok(())) => continue,
            Ok(Err(e)) => e,
            Err(p) => format!(
                "PANIC: {}",
                p.downcast_ref::<String>()
                    .cloned()
                    .or_else(|| p.downcast_ref::<&str>().map(|s| (*s).to_owned()))
                    .unwrap_or_default()
            ),
        };
        let key: String = msg
            .split_once(": ")
            .map_or(msg.as_str(), |(_, rest)| rest)
            .split(['"', '{', '('])
            .next()
            .unwrap_or_default()
            .chars()
            .filter(|c| !c.is_ascii_digit())
            .take(60)
            .collect();
        if !failures.iter().any(|(k, _, _)| *k == key) {
            eprintln!("cells fuzz failure (seed {seed:#x}, small_limits {small}): {msg}");
            failures.push((key, seed, small));
        }
    }
    std::panic::set_hook(prev_hook);
    eprintln!(
        "cells fuzz: base seed {base:#x}, {ran} sequences x {steps} steps, {} frames, {} decoded, \
         {} applied, {} control actions, slowest frame {:?}, {} distinct failures",
        stats.frames,
        stats.decoded,
        stats.applied,
        stats.control,
        stats.slowest,
        failures.len()
    );
    assert!(stats.applied > 0, "the harness applied nothing");
    assert!(
        failures.is_empty(),
        "{} distinct failures, see stderr",
        failures.len()
    );
}

/// Cost of the largest grid the viewer accepts, reached by a FULL frame with no rows (52 bytes on
/// the wire): what the mirror and the screen hold and how long apply takes, alternating shapes so
/// every frame reallocates. Prints the figures; asserts only that the ceiling holds.
#[test]
fn a_tiny_full_frame_at_the_viewer_ceiling() {
    let mut state = CellsState::new(&Theme::default());
    let mut screen = Screen::new(80, 24);
    let shapes = [(4096u16, 512u16), (512, 4096), (2048, 1024)];
    let mut worst = Duration::ZERO;
    let mut wire = 0;
    for (i, &(cols, rows)) in shapes.iter().cycle().take(6).enumerate() {
        let mut rng = Rng::new(i as u64);
        let mut f = gen_frame(&mut rng, 1, 1, true, 1, i as u64 + 1);
        f.header.cols = cols;
        f.header.rows = rows;
        f.header.cursor_col = 0;
        f.header.cursor_row = 0;
        f.rows.clear();
        f.clusters.clear();
        f.hyperlinks = None;
        f.header.flags &= !termd_client::cells::cells_flags::HAS_HYPERLINKS;
        f.header.dirty_row_count = 0;
        let payload = encode_cells_payload(&f).unwrap();
        wire = payload.len();
        let t0 = Instant::now();
        let frame = state
            .decode("ceiling", &payload)
            .expect("within the viewer ceiling");
        assert!(matches!(
            state.apply("ceiling", frame, &mut screen),
            CellsStep::Applied(_)
        ));
        worst = worst.max(t0.elapsed());
    }
    let held = screen.cells.capacity() * std::mem::size_of::<Cell>()
        + screen.styles.capacity() * std::mem::size_of::<StyleEntry>();
    eprintln!(
        "viewer ceiling: a {wire}-byte FULL makes the working screen hold {held} B \
         ({} B/cell screen, {} styles, 0 B/cell mirror); worst apply {worst:?}",
        std::mem::size_of::<Cell>(),
        screen.styles.len()
    );
    let mut too_big = gen_frame(&mut Rng::new(9), 1, 1, true, 1, 9);
    too_big.header.cols = 4096;
    too_big.header.rows = 4096;
    too_big.rows.clear();
    too_big.clusters.clear();
    too_big.hyperlinks = None;
    too_big.header.flags &= !termd_client::cells::cells_flags::HAS_HYPERLINKS;
    too_big.header.dirty_row_count = 0;
    too_big.header.cursor_col = 0;
    too_big.header.cursor_row = 0;
    assert!(state
        .decode("ceiling", &encode_cells_payload(&too_big).unwrap())
        .is_err());
}
