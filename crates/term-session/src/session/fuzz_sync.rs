//! Deterministic fuzz of what happens to an applied `CELLS` frame after `CellsState::apply`: the
//! worker's `PendingFillDelta::merge` (`cells_fill`), `sync_screen_into` into the published slot
//! and its second merge, `ping_pong_sync_screen` into the reader's front/back pair and the
//! reader's third merge (`last_fill_delta`), in the same order `SessionWorker` and
//! `TerminalSession::pump` run them, with publishes and pumps skipped at random (a hidden panel, a
//! busy UI thread).
//!
//! Checks after every pump: the front screen equals the published one (cells, flags, clusters,
//! links, cursor, colors), satisfies the screen invariants, and bumps `generation` and the
//! changed rows' `row_gen` past the generation the reader last saw; after every take, the merged
//! fill delta covers every cell that changed since the previous take.
//!
//! `SYNC_FUZZ_ITERS` / `SYNC_FUZZ_SEED` / `SYNC_FUZZ_SECS` scale a long run (release).

use super::*;
use crate::cells::fuzz::{check_fill_covers, check_screen, env_u64, gen_frame, mutate, Rng};
use crate::cells::{CellsState, CellsStep};
use std::panic::{catch_unwind, AssertUnwindSafe};
use std::time::{Duration, Instant};
use termd_client::cells::encode_cells_payload;

struct Seen {
    cols: u16,
    rows: u16,
    cells: Vec<Cell>,
    styles: Vec<term_cells::StyleEntry>,
    default_fg: u32,
    text: Vec<String>,
    generation: u64,
}

fn seen(s: &Screen) -> Seen {
    Seen {
        cols: s.cols,
        rows: s.rows,
        cells: s.cells.clone(),
        styles: s.styles.clone(),
        default_fg: s.default_fg,
        text: s
            .cells
            .iter()
            .map(|c| s.content_str(c).into_owned())
            .collect(),
        generation: s.generation,
    }
}

#[inline]
fn seen_resolved_style(
    styles: &[term_cells::StyleEntry],
    idx: u16,
    fallback_fg: u32,
) -> (u32, u32, u32, u16) {
    let st = styles
        .get(usize::from(idx))
        .copied()
        .unwrap_or_else(|| term_cells::StyleEntry::blank(fallback_fg));
    (st.fg, st.bg, st.ul, st.attrs)
}

fn same_published(front: &Screen, slot: &Screen) -> Result<(), String> {
    if (front.cols, front.rows) != (slot.cols, slot.rows) {
        return Err("front size differs from the published screen".into());
    }
    if front.styles_gen != slot.styles_gen || front.styles != slot.styles {
        return Err(format!(
            "front styles (gen {}, len {}) differ from published (gen {}, len {})",
            front.styles_gen,
            front.styles.len(),
            slot.styles_gen,
            slot.styles.len()
        ));
    }
    if front.cells != slot.cells {
        let i = front
            .cells
            .iter()
            .zip(&slot.cells)
            .position(|(a, b)| a != b)
            .unwrap_or(0);
        return Err(format!(
            "front cell ({},{}) differs from the published screen",
            i % usize::from(front.cols.max(1)),
            i / usize::from(front.cols.max(1))
        ));
    }
    if front.wrapped != slot.wrapped {
        return Err("front soft-wrap flags differ".into());
    }
    if front.clusters != slot.clusters {
        return Err(format!(
            "front clusters ({}) differ from published ({})",
            front.clusters.len(),
            slot.clusters.len()
        ));
    }
    if front.hyperlinks != slot.hyperlinks || front.link_spans != slot.link_spans {
        return Err("front links differ".into());
    }
    if front.cursor != slot.cursor {
        return Err("front cursor differs".into());
    }
    if (front.default_fg, front.default_bg, front.cursor_color)
        != (slot.default_fg, slot.default_bg, slot.cursor_color)
    {
        return Err("front default colors differ".into());
    }
    Ok(())
}

const SIZES: &[(u16, u16)] = &[(1, 1), (3, 2), (8, 4), (13, 7), (80, 24), (40, 2)];

fn run(seed: u64, steps: usize, stats: &mut [u64; 4]) -> Result<(), String> {
    let mut rng = Rng::new(seed);
    let themes = [Theme::default(), {
        let mut t = Theme::default();
        t.palette[1] = term_cells::rgb(1, 2, 3);
        t.fg = term_cells::rgb(9, 9, 9);
        t
    }];
    let mut state = CellsState::new(&themes[0]);
    let initial = Screen::new(80, 24);
    let mut working = initial.clone();
    let mut cells_fill = PendingFillDelta::default();
    let mut cleared_pending = false;
    let mut slot_screen = initial.clone();
    let mut slot_pending = PendingFillDelta::default();
    let mut has_news = false;
    let mut front = Arc::new(initial.clone());
    let mut back = Arc::new(initial);
    let mut last_fill: Option<ScreenFillDelta> = None;
    let mut host_seen = seen(&front);
    let (mut cols, mut rows) = *rng.pick(SIZES);
    let mut seq = 0u64;
    let mut donor = Vec::new();
    for step in 0..steps {
        // Worker: a few frames or controls.
        for _ in 0..rng.range(1, 4) {
            let a = rng.below(100);
            if a < 4 {
                let t = &themes[rng.below(2) as usize];
                if let Some(d) = state.re_resolve_theme(t, &mut working) {
                    cells_fill.merge(&d, working.cols, working.rows);
                }
                continue;
            }
            if a < 6 {
                state.reset();
                clear_screen_cells(&mut working);
                cells_fill.take();
                cleared_pending = true;
                continue;
            }
            if a < 8 {
                state.on_lagged();
                continue;
            }
            seq += rng.range(1, 50);
            let have = state.last_frame_id.is_some();
            let payload = if a < 70 && have {
                let id = state.last_frame_id.unwrap_or(0).wrapping_add(1).max(1);
                encode_cells_payload(&gen_frame(&mut rng, cols, rows, false, id, seq)).unwrap()
            } else if a < 88 || !have {
                if rng.chance(1, 3) {
                    (cols, rows) = *rng.pick(SIZES);
                }
                encode_cells_payload(&gen_frame(&mut rng, cols, rows, true, 1, seq)).unwrap()
            } else {
                let id = state.last_frame_id.unwrap_or(0).wrapping_add(1).max(1);
                let full = rng.chance(1, 3);
                let f = gen_frame(&mut rng, cols, rows, full, if full { 1 } else { id }, seq);
                let mut b = encode_cells_payload(&f).unwrap();
                mutate(&mut rng, &mut b, &donor);
                b
            };
            stats[0] += 1;
            let Ok(frame) = state.decode("sync", &payload) else {
                continue;
            };
            let full = frame.header.is_full();
            if let CellsStep::Applied(ap) = state.apply("sync", frame, &mut working) {
                stats[1] += 1;
                if full {
                    (cols, rows) = (working.cols, working.rows);
                }
                donor.clone_from(&payload);
                if ap.changed || ap.fill.resized {
                    cells_fill.merge(&ap.fill, working.cols, working.rows);
                }
            }
        }
        check_screen(&working).map_err(|e| format!("step {step} working: {e}"))?;
        // Worker publish (skipped at random: hidden panel, coalescing).
        if rng.chance(2, 3) {
            stats[2] += 1;
            let mut scratch = PendingFillDelta::default();
            if std::mem::take(&mut cleared_pending) {
                cells_fill.take();
                scratch.has_fill = true;
                scratch.delta = ScreenFillDelta {
                    resized: true,
                    ..ScreenFillDelta::default()
                };
            } else if let Some(d) = cells_fill.take() {
                scratch.has_fill = true;
                scratch.delta = d;
            }
            let copied = sync_screen_into(&working, &working.title, &mut slot_screen);
            if scratch.has_fill {
                slot_pending.merge(&scratch.delta, working.cols, working.rows);
            }
            has_news |= copied || scratch.has_fill;
            same_published(&slot_screen, &working)
                .map_err(|e| format!("step {step} slot vs working: {e}"))?;
        }
        // Reader pump.
        if has_news && rng.chance(1, 2) {
            stats[3] += 1;
            has_news = false;
            let prev = seen(&front);
            let prev_row_gen = front.row_gen.clone();
            let changed = ping_pong_sync_screen(
                &slot_screen,
                slot_screen.modes,
                &slot_screen.title,
                &mut front,
                &mut back,
            );
            if let Some(next) = slot_pending.take() {
                match &mut last_fill {
                    Some(existing) => {
                        let mut acc = PendingFillDelta {
                            has_fill: true,
                            delta: std::mem::take(existing),
                        };
                        acc.merge(&next, front.cols, front.rows);
                        *existing = acc.delta;
                    }
                    None => last_fill = Some(next),
                }
            }
            same_published(&front, &slot_screen)
                .map_err(|e| format!("step {step} front vs published: {e}"))?;
            check_screen(&front).map_err(|e| format!("step {step} front: {e}"))?;
            let now = seen(&front);
            let resolved_style_diff = (now.cols, now.rows) == (prev.cols, prev.rows)
                && now.cells.iter().zip(&prev.cells).any(|(a, b)| {
                    seen_resolved_style(&now.styles, a.style, now.default_fg)
                        != seen_resolved_style(&prev.styles, b.style, prev.default_fg)
                });
            let grid_changed = (now.cols, now.rows) != (prev.cols, prev.rows)
                || now.cells != prev.cells
                || resolved_style_diff
                || now.text != prev.text;
            if grid_changed && (!changed || front.generation <= prev.generation) {
                return Err(format!(
                    "step {step}: front grid changed but generation {} -> {} (changed={changed})",
                    prev.generation, front.generation
                ));
            }
            if (now.cols, now.rows) == (prev.cols, prev.rows) {
                let c = usize::from(now.cols);
                for (r, (&gen_now, &gen_was)) in front.row_gen.iter().zip(&prev_row_gen).enumerate()
                {
                    let row_changed = now.cells[r * c..(r + 1) * c]
                        != prev.cells[r * c..(r + 1) * c]
                        || now.cells[r * c..(r + 1) * c]
                            .iter()
                            .zip(&prev.cells[r * c..(r + 1) * c])
                            .any(|(a, b)| {
                                seen_resolved_style(&now.styles, a.style, now.default_fg)
                                    != seen_resolved_style(&prev.styles, b.style, prev.default_fg)
                            })
                        || now.text[r * c..(r + 1) * c] != prev.text[r * c..(r + 1) * c];
                    if row_changed && gen_now <= prev.generation {
                        return Err(format!(
                            "step {step}: front row {r} changed but row_gen {gen_now} (was \
                             {gen_was}) <= last seen generation {}",
                            prev.generation
                        ));
                    }
                }
            }
        }
        // Host takes the fill delta (it may skip a pump or several).
        if rng.chance(1, 2) {
            if let Some(fill) = last_fill.take() {
                check_fill_covers(
                    host_seen.cols,
                    host_seen.rows,
                    &host_seen.cells,
                    &host_seen.styles,
                    host_seen.default_fg,
                    &host_seen.text,
                    &front,
                    &fill,
                )
                .map_err(|e| format!("step {step} merged fill: {e}"))?;
                host_seen = seen(&front);
            } else if (front.cols, front.rows) != (host_seen.cols, host_seen.rows)
                || front.cells != host_seen.cells
                || front.cells.iter().zip(&host_seen.cells).any(|(a, b)| {
                    seen_resolved_style(&front.styles, a.style, front.default_fg)
                        != seen_resolved_style(&host_seen.styles, b.style, host_seen.default_fg)
                })
            {
                return Err(format!(
                    "step {step}: front changed with no fill delta to take"
                ));
            }
        }
    }
    Ok(())
}

#[test]
fn fuzz_cells_fill_merge_and_ping_pong_publish() {
    let iters = env_u64("SYNC_FUZZ_ITERS", 200);
    let base = env_u64("SYNC_FUZZ_SEED", 0x5c_5eed);
    let steps = env_u64("SYNC_FUZZ_STEPS", 30) as usize;
    let budget = Duration::from_secs(env_u64("SYNC_FUZZ_SECS", 240));
    let prev_hook = std::panic::take_hook();
    std::panic::set_hook(Box::new(|_| {}));
    let start = Instant::now();
    let mut stats = [0u64; 4];
    let mut failures: Vec<String> = Vec::new();
    let mut ran = 0u64;
    for i in 0..iters {
        if start.elapsed() > budget {
            break;
        }
        ran += 1;
        let seed = base.wrapping_add(i.wrapping_mul(0x9e37_79b9));
        let msg = match catch_unwind(AssertUnwindSafe(|| run(seed, steps, &mut stats))) {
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
            .map_or(msg.as_str(), |(_, r)| r)
            .split(['"', '{', '('])
            .next()
            .unwrap_or_default()
            .chars()
            .filter(|c| !c.is_ascii_digit())
            .take(60)
            .collect();
        if !failures.contains(&key) {
            eprintln!("sync fuzz failure (seed {seed:#x}): {msg}");
            failures.push(key);
        }
    }
    std::panic::set_hook(prev_hook);
    eprintln!(
        "sync fuzz: base {base:#x}, {ran} sequences x {steps} steps, {} frames, {} applied, {} \
         publishes, {} pumps, {} distinct failures",
        stats[0],
        stats[1],
        stats[2],
        stats[3],
        failures.len()
    );
    assert!(stats[3] > 0, "no pump ran");
    assert!(failures.is_empty(), "{} distinct failures", failures.len());
}
