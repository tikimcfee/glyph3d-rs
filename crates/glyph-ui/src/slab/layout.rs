//! Zero-allocation two-pass SoA layout solver for [`UiSlab`] with exact parity against
//! [`crate::layout::solve_layout`].
//!
//! Adapted from `anomalyco/blood` (`pkg/ui/slab/layout.blood`, MIT License — see `NOTICE`),
//! implementing `glyph-ui`'s `Row`/`Column`/`Overlay` + `Fixed`/`Fill`/`Fit`/`Rel` +
//! `min`/`max`/`margin`/`padding`/`gap` semantics over flat SoA columns with incremental subtree
//! memoization and exact 1/64-px translation reuse.

use crate::layout::{clean_non_neg, Align, Flow, Size};

use super::memo::{can_exact_shift, is_exact_64, translate_subtree, SolveStats, EXACT_LIMIT};
use super::storage::{DirtyFlags, FillItem, NodeId, UiSlab, NONE_SLOT};

#[inline]
fn clamp_axis(value: f32, min: f32, max: Option<f32>) -> f32 {
    let lo = clean_non_neg(min);
    let mut v = clean_non_neg(value).max(lo);
    if let Some(hi) = max {
        if hi.is_finite() {
            v = v.min(hi.max(0.0).max(lo));
        }
    }
    v
}

#[inline]
fn align_offset(align: Align, avail: f32, size: f32) -> f32 {
    let slack = (avail - size).max(0.0);
    match align {
        Align::Start | Align::Stretch => 0.0,
        Align::Center => slack * 0.5,
        Align::End => slack,
    }
}

#[inline]
fn avail_bits_eq(a: (f32, f32), b: (f32, f32)) -> bool {
    a.0.to_bits() == b.0.to_bits() && a.1.to_bits() == b.1.to_bits()
}

#[inline]
fn rect_bits_eq(a: [f32; 4], b: [f32; 4]) -> bool {
    a[0].to_bits() == b[0].to_bits()
        && a[1].to_bits() == b[1].to_bits()
        && a[2].to_bits() == b[2].to_bits()
        && a[3].to_bits() == b[3].to_bits()
}

/// Distribute `remaining` main-axis space across `Fill` items into reusable scratch slices,
/// matching `crate::layout::distribute_fill` bit-for-bit with zero warm heap allocations.
fn distribute_fill_into(
    remaining: f32,
    items: &[FillItem],
    results: &mut Vec<f32>,
    frozen: &mut Vec<bool>,
    active: &mut Vec<(usize, f32, f32)>,
) {
    results.clear();
    results.resize(items.len(), 0.0);
    frozen.clear();
    frozen.resize(items.len(), false);
    let mut rem = clean_non_neg(remaining);

    for (i, item) in items.iter().enumerate() {
        if !item.weight.is_finite() || item.weight <= 0.0 {
            let v = clamp_axis(0.0, item.min, item.max);
            results[i] = v;
            frozen[i] = true;
            rem = (rem - v).max(0.0);
        }
    }

    loop {
        let mut total_weight = 0.0_f32;
        for (i, item) in items.iter().enumerate() {
            if !frozen[i] {
                total_weight += item.weight;
            }
        }
        if !total_weight.is_finite() || total_weight <= 0.0 {
            for (i, item) in items.iter().enumerate() {
                if !frozen[i] {
                    results[i] = clamp_axis(0.0, item.min, item.max);
                    frozen[i] = true;
                }
            }
            break;
        }

        let mut total_violation = 0.0_f32;
        active.clear();
        for (i, item) in items.iter().enumerate() {
            if frozen[i] {
                continue;
            }
            let raw = rem * (item.weight / total_weight);
            let clamped = clamp_axis(raw, item.min, item.max);
            total_violation += clamped - raw;
            active.push((i, raw, clamped));
        }

        if total_violation.abs() <= 1e-5 {
            let mut froze_any = false;
            for &(i, raw, clamped) in active.iter() {
                if (clamped - raw).abs() > 1e-5 {
                    results[i] = clamped;
                    frozen[i] = true;
                    rem = (rem - clamped).max(0.0);
                    froze_any = true;
                }
            }
            if !froze_any {
                for &(i, _, clamped) in active.iter() {
                    results[i] = clamped;
                }
                break;
            }
        } else if total_violation > 0.0 {
            let mut froze_any = false;
            for &(i, raw, clamped) in active.iter() {
                if clamped > raw + 1e-5 {
                    results[i] = clamped;
                    frozen[i] = true;
                    rem = (rem - clamped).max(0.0);
                    froze_any = true;
                }
            }
            if !froze_any {
                for &(i, _, clamped) in active.iter() {
                    results[i] = clamped;
                }
                break;
            }
        } else {
            let mut froze_any = false;
            for &(i, raw, clamped) in active.iter() {
                if clamped < raw - 1e-5 {
                    results[i] = clamped;
                    frozen[i] = true;
                    rem = (rem - clamped).max(0.0);
                    froze_any = true;
                }
            }
            if !froze_any {
                for &(i, _, clamped) in active.iter() {
                    results[i] = clamped;
                }
                break;
            }
        }
    }
}

/// Pass 1: measure intrinsic / `Fit` sizes bottom-up, skipping clean subtrees whose measurement
/// cannot depend on `parent_inner` (or whose `parent_inner` is unchanged).
fn measure_node(slab: &mut UiSlab, slot: usize, parent_inner: (f32, f32), stats: &mut SolveStats) {
    if slab.is_layout_valid(slot)
        && !slab.dirty[slot].contains(DirtyFlags::MEASURE)
        && (!slab.has_rel(slot) || avail_bits_eq(slab.last_measure_avail[slot], parent_inner))
    {
        stats.measure_memo_hits += 1;
        return;
    }

    stats.measured_nodes += 1;

    let walk = slab.walk[slot];
    let flow = slab.flow[slot];
    let padding = slab.padding[slot];
    let pad_x = padding.horizontal();
    let pad_y = padding.vertical();
    let margin_x = walk.margin.horizontal();
    let margin_y = walk.margin.vertical();
    let gap = clean_non_neg(slab.gap[slot]);

    let est_w = match walk.width {
        Size::Fixed(v) => clamp_axis(v, walk.min_width, walk.max_width),
        Size::Rel(f) => clamp_axis(
            parent_inner.0 * clean_non_neg(f),
            walk.min_width,
            walk.max_width,
        ),
        Size::Fill { .. } | Size::Fit => (parent_inner.0 - margin_x).max(0.0),
    };
    let est_h = match walk.height {
        Size::Fixed(v) => clamp_axis(v, walk.min_height, walk.max_height),
        Size::Rel(f) => clamp_axis(
            parent_inner.1 * clean_non_neg(f),
            walk.min_height,
            walk.max_height,
        ),
        Size::Fill { .. } | Size::Fit => (parent_inner.1 - margin_y).max(0.0),
    };
    let child_avail = ((est_w - pad_x).max(0.0), (est_h - pad_y).max(0.0));

    let mut subtree_rel = matches!(walk.width, Size::Rel(_)) || matches!(walk.height, Size::Rel(_));
    let mut child_needs_place = false;
    let mut children_w = 0.0_f32;
    let mut children_h = 0.0_f32;
    let mut idx = 0usize;
    let mut child = slab.first_child[slot];
    while child != NONE_SLOT {
        let c = child as usize;
        measure_node(slab, c, child_avail, stats);
        if slab.has_rel(c) {
            subtree_rel = true;
        }
        if slab.dirty[c].intersects(DirtyFlags::PLACE.union(DirtyFlags::SUBTREE)) {
            child_needs_place = true;
        }
        let mc = slab.measured_size[c];
        let c_margin = slab.walk[c].margin;
        let outer_w = mc.0 + c_margin.horizontal();
        let outer_h = mc.1 + c_margin.vertical();
        match flow {
            Flow::Row => {
                if idx > 0 {
                    children_w += gap;
                }
                children_w += outer_w;
                children_h = children_h.max(outer_h);
            }
            Flow::Column => {
                if idx > 0 {
                    children_h += gap;
                }
                children_h += outer_h;
                children_w = children_w.max(outer_w);
            }
            Flow::Overlay => {
                children_w = children_w.max(outer_w);
                children_h = children_h.max(outer_h);
            }
        }
        child = slab.next_sibling[c];
        idx += 1;
    }

    let intrinsic = slab.intrinsic[slot];
    let content_w = children_w.max(clean_non_neg(intrinsic.0));
    let content_h = children_h.max(clean_non_neg(intrinsic.1));
    let fit_w = clamp_axis(content_w + pad_x, walk.min_width, walk.max_width);
    let fit_h = clamp_axis(content_h + pad_y, walk.min_height, walk.max_height);

    let measured_w = match walk.width {
        Size::Fixed(v) => clamp_axis(v, walk.min_width, walk.max_width),
        Size::Rel(f) => clamp_axis(
            parent_inner.0 * clean_non_neg(f),
            walk.min_width,
            walk.max_width,
        ),
        Size::Fit | Size::Fill { .. } => fit_w,
    };
    let measured_h = match walk.height {
        Size::Fixed(v) => clamp_axis(v, walk.min_height, walk.max_height),
        Size::Rel(f) => clamp_axis(
            parent_inner.1 * clean_non_neg(f),
            walk.min_height,
            walk.max_height,
        ),
        Size::Fit | Size::Fill { .. } => fit_h,
    };

    let fit_changed = slab.fit_size[slot].0.to_bits() != fit_w.to_bits()
        || slab.fit_size[slot].1.to_bits() != fit_h.to_bits()
        || slab.measured_size[slot].0.to_bits() != measured_w.to_bits()
        || slab.measured_size[slot].1.to_bits() != measured_h.to_bits();

    slab.fit_size[slot] = (fit_w, fit_h);
    slab.measured_size[slot] = (measured_w, measured_h);
    slab.last_measure_avail[slot] = parent_inner;
    slab.set_has_rel(slot, subtree_rel);
    slab.dirty[slot].remove(DirtyFlags::MEASURE);
    if fit_changed {
        slab.dirty[slot].insert(DirtyFlags::PLACE);
    }
    if child_needs_place {
        slab.dirty[slot].insert(DirtyFlags::SUBTREE.union(DirtyFlags::PLACE));
    }
}

/// Pass 2: resolve child rectangles top-down, skipping clean subtrees with identical incoming
/// bounds and translating clean fixed-size subtrees in-place when shifted by an exact 1/64-px
/// delta.
fn place_node(slab: &mut UiSlab, slot: usize, rect: [f32; 4], stats: &mut SolveStats) {
    let clean_subtree = slab.is_layout_valid(slot)
        && !slab.dirty[slot].intersects(
            DirtyFlags::SELF
                .union(DirtyFlags::PLACE)
                .union(DirtyFlags::SUBTREE),
        )
        && slab.solved_col_rev[slot] == slab.col_rev[slot]
        && slab.solved_row_rev[slot] == slab.row_rev[slot];

    if clean_subtree {
        let prev = slab.last_placed_rect[slot];
        if rect_bits_eq(rect, prev) {
            stats.place_memo_hits += 1;
            return;
        }
        if rect[2].to_bits() == prev[2].to_bits() && rect[3].to_bits() == prev[3].to_bits() {
            let dx = rect[0] - prev[0];
            let dy = rect[1] - prev[1];
            if can_exact_shift(slab, slot, prev, rect, dx, dy) {
                translate_subtree(slab, slot, dx, dy);
                stats.place_memo_shifts += 1;
                return;
            }
        }
    }

    stats.placed_nodes += 1;
    slab.rect[slot] = rect;
    slab.last_placed_rect[slot] = rect;

    let padding = slab.padding[slot];
    let walk = slab.walk[slot];
    let pad_l = clean_non_neg(padding.left);
    let pad_r = clean_non_neg(padding.right);
    let pad_t = clean_non_neg(padding.top);
    let pad_b = clean_non_neg(padding.bottom);
    let ml_self = clean_non_neg(walk.margin.left);
    let mr_self = clean_non_neg(walk.margin.right);
    let mt_self = clean_non_neg(walk.margin.top);
    let mb_self = clean_non_neg(walk.margin.bottom);
    let gap = clean_non_neg(slab.gap[slot]);

    let mut ex = is_exact_64(rect[0])
        && is_exact_64(rect[2])
        && is_exact_64(pad_l)
        && is_exact_64(pad_r)
        && is_exact_64(ml_self)
        && is_exact_64(mr_self)
        && is_exact_64(gap);
    let mut ey = is_exact_64(rect[1])
        && is_exact_64(rect[3])
        && is_exact_64(pad_t)
        && is_exact_64(pad_b)
        && is_exact_64(mt_self)
        && is_exact_64(mb_self)
        && is_exact_64(gap);
    let mut mx = rect[0].abs() + rect[2].abs() + pad_l + pad_r + ml_self + mr_self + gap;
    let mut my = rect[1].abs() + rect[3].abs() + pad_t + pad_b + mt_self + mb_self + gap;
    if mx > EXACT_LIMIT {
        ex = false;
    }
    if my > EXACT_LIMIT {
        ey = false;
    }

    let first_child = slab.first_child[slot];
    if first_child != NONE_SLOT {
        let flow = slab.flow[slot];
        let align = slab.align[slot];
        let inner_x = rect[0] + pad_l;
        let inner_y = rect[1] + pad_t;
        let inner_w = (rect[2] - pad_l - pad_r).max(0.0);
        let inner_h = (rect[3] - pad_t - pad_b).max(0.0);
        let n = slab.child_count[slot] as usize;
        let total_gaps = if n > 1 { gap * (n - 1) as f32 } else { 0.0 };

        match flow {
            Flow::Row => {
                slab.scratch_fill_slots.clear();
                slab.scratch_fill_items.clear();
                let mut used_w = total_gaps;

                let mut child = first_child;
                while child != NONE_SLOT {
                    let c = child as usize;
                    let c_walk = slab.walk[c];
                    used_w += c_walk.margin.horizontal();
                    match c_walk.width {
                        Size::Fixed(v) => {
                            let w = clamp_axis(v, c_walk.min_width, c_walk.max_width);
                            slab.solved_main[c] = w;
                            used_w += w;
                        }
                        Size::Rel(f) => {
                            let w = clamp_axis(
                                inner_w * clean_non_neg(f),
                                c_walk.min_width,
                                c_walk.max_width,
                            );
                            slab.solved_main[c] = w;
                            used_w += w;
                        }
                        Size::Fit => {
                            let w = slab.fit_size[c].0;
                            slab.solved_main[c] = w;
                            used_w += w;
                        }
                        Size::Fill { weight } => {
                            slab.scratch_fill_slots.push(child);
                            slab.scratch_fill_items.push(FillItem {
                                weight,
                                min: c_walk.min_width,
                                max: c_walk.max_width,
                            });
                        }
                    }
                    child = slab.next_sibling[c];
                }

                if !slab.scratch_fill_items.is_empty() {
                    let rem_w = (inner_w - used_w).max(0.0);
                    distribute_fill_into(
                        rem_w,
                        &slab.scratch_fill_items,
                        &mut slab.scratch_fill_results,
                        &mut slab.scratch_fill_frozen,
                        &mut slab.scratch_fill_active,
                    );
                    for i in 0..slab.scratch_fill_slots.len() {
                        let c = slab.scratch_fill_slots[i] as usize;
                        slab.solved_main[c] = slab.scratch_fill_results[i];
                    }
                }

                let mut cursor_x = inner_x;
                let mut child = first_child;
                while child != NONE_SLOT {
                    let c = child as usize;
                    let next = slab.next_sibling[c];
                    let c_walk = slab.walk[c];
                    let ml = clean_non_neg(c_walk.margin.left);
                    let mr = clean_non_neg(c_walk.margin.right);
                    let mt = clean_non_neg(c_walk.margin.top);
                    let mb = clean_non_neg(c_walk.margin.bottom);
                    let avail_cross = (inner_h - mt - mb).max(0.0);

                    let cw = slab.solved_main[c];
                    let ch = match c_walk.height {
                        Size::Fixed(v) => clamp_axis(v, c_walk.min_height, c_walk.max_height),
                        Size::Rel(f) => clamp_axis(
                            inner_h * clean_non_neg(f),
                            c_walk.min_height,
                            c_walk.max_height,
                        ),
                        Size::Fill { .. } => {
                            clamp_axis(avail_cross, c_walk.min_height, c_walk.max_height)
                        }
                        Size::Fit => {
                            if align == Align::Stretch {
                                clamp_axis(avail_cross, c_walk.min_height, c_walk.max_height)
                            } else {
                                slab.fit_size[c].1
                            }
                        }
                    };

                    let cx = cursor_x + ml;
                    let cy = inner_y + mt + align_offset(align, avail_cross, ch);
                    place_node(slab, c, [cx, cy, cw, ch], stats);
                    ex = ex && slab.is_exact_x(c);
                    ey = ey && slab.is_exact_y(c);
                    mx = mx.max(slab.max_abs_x[c]);
                    my = my.max(slab.max_abs_y[c]);
                    cursor_x = cx + cw + mr + gap;
                    child = next;
                }
            }
            Flow::Column => {
                slab.scratch_fill_slots.clear();
                slab.scratch_fill_items.clear();
                let mut used_h = total_gaps;

                let mut child = first_child;
                while child != NONE_SLOT {
                    let c = child as usize;
                    let c_walk = slab.walk[c];
                    used_h += c_walk.margin.vertical();
                    match c_walk.height {
                        Size::Fixed(v) => {
                            let h = clamp_axis(v, c_walk.min_height, c_walk.max_height);
                            slab.solved_main[c] = h;
                            used_h += h;
                        }
                        Size::Rel(f) => {
                            let h = clamp_axis(
                                inner_h * clean_non_neg(f),
                                c_walk.min_height,
                                c_walk.max_height,
                            );
                            slab.solved_main[c] = h;
                            used_h += h;
                        }
                        Size::Fit => {
                            let h = slab.fit_size[c].1;
                            slab.solved_main[c] = h;
                            used_h += h;
                        }
                        Size::Fill { weight } => {
                            slab.scratch_fill_slots.push(child);
                            slab.scratch_fill_items.push(FillItem {
                                weight,
                                min: c_walk.min_height,
                                max: c_walk.max_height,
                            });
                        }
                    }
                    child = slab.next_sibling[c];
                }

                if !slab.scratch_fill_items.is_empty() {
                    let rem_h = (inner_h - used_h).max(0.0);
                    distribute_fill_into(
                        rem_h,
                        &slab.scratch_fill_items,
                        &mut slab.scratch_fill_results,
                        &mut slab.scratch_fill_frozen,
                        &mut slab.scratch_fill_active,
                    );
                    for i in 0..slab.scratch_fill_slots.len() {
                        let c = slab.scratch_fill_slots[i] as usize;
                        slab.solved_main[c] = slab.scratch_fill_results[i];
                    }
                }

                let mut cursor_y = inner_y;
                let mut child = first_child;
                while child != NONE_SLOT {
                    let c = child as usize;
                    let next = slab.next_sibling[c];
                    let c_walk = slab.walk[c];
                    let ml = clean_non_neg(c_walk.margin.left);
                    let mr = clean_non_neg(c_walk.margin.right);
                    let mt = clean_non_neg(c_walk.margin.top);
                    let mb = clean_non_neg(c_walk.margin.bottom);
                    let avail_cross = (inner_w - ml - mr).max(0.0);

                    let ch = slab.solved_main[c];
                    let cw = match c_walk.width {
                        Size::Fixed(v) => clamp_axis(v, c_walk.min_width, c_walk.max_width),
                        Size::Rel(f) => clamp_axis(
                            inner_w * clean_non_neg(f),
                            c_walk.min_width,
                            c_walk.max_width,
                        ),
                        Size::Fill { .. } => {
                            clamp_axis(avail_cross, c_walk.min_width, c_walk.max_width)
                        }
                        Size::Fit => {
                            if align == Align::Stretch {
                                clamp_axis(avail_cross, c_walk.min_width, c_walk.max_width)
                            } else {
                                slab.fit_size[c].0
                            }
                        }
                    };

                    let cx = inner_x + ml + align_offset(align, avail_cross, cw);
                    let cy = cursor_y + mt;
                    place_node(slab, c, [cx, cy, cw, ch], stats);
                    ex = ex && slab.is_exact_x(c);
                    ey = ey && slab.is_exact_y(c);
                    mx = mx.max(slab.max_abs_x[c]);
                    my = my.max(slab.max_abs_y[c]);
                    cursor_y = cy + ch + mb + gap;
                    child = next;
                }
            }
            Flow::Overlay => {
                let mut child = first_child;
                while child != NONE_SLOT {
                    let c = child as usize;
                    let next = slab.next_sibling[c];
                    let c_walk = slab.walk[c];
                    let ml = clean_non_neg(c_walk.margin.left);
                    let mr = clean_non_neg(c_walk.margin.right);
                    let mt = clean_non_neg(c_walk.margin.top);
                    let mb = clean_non_neg(c_walk.margin.bottom);
                    let avail_w = (inner_w - ml - mr).max(0.0);
                    let avail_h = (inner_h - mt - mb).max(0.0);

                    let cw = match c_walk.width {
                        Size::Fixed(v) => clamp_axis(v, c_walk.min_width, c_walk.max_width),
                        Size::Rel(f) => clamp_axis(
                            inner_w * clean_non_neg(f),
                            c_walk.min_width,
                            c_walk.max_width,
                        ),
                        Size::Fill { .. } => {
                            clamp_axis(avail_w, c_walk.min_width, c_walk.max_width)
                        }
                        Size::Fit => {
                            if align == Align::Stretch {
                                clamp_axis(avail_w, c_walk.min_width, c_walk.max_width)
                            } else {
                                slab.fit_size[c].0
                            }
                        }
                    };
                    let ch = match c_walk.height {
                        Size::Fixed(v) => clamp_axis(v, c_walk.min_height, c_walk.max_height),
                        Size::Rel(f) => clamp_axis(
                            inner_h * clean_non_neg(f),
                            c_walk.min_height,
                            c_walk.max_height,
                        ),
                        Size::Fill { .. } => {
                            clamp_axis(avail_h, c_walk.min_height, c_walk.max_height)
                        }
                        Size::Fit => {
                            if align == Align::Stretch {
                                clamp_axis(avail_h, c_walk.min_height, c_walk.max_height)
                            } else {
                                slab.fit_size[c].1
                            }
                        }
                    };

                    let cx = inner_x + ml + align_offset(align, avail_w, cw);
                    let cy = inner_y + mt + align_offset(align, avail_h, ch);
                    place_node(slab, c, [cx, cy, cw, ch], stats);
                    ex = ex && slab.is_exact_x(c);
                    ey = ey && slab.is_exact_y(c);
                    mx = mx.max(slab.max_abs_x[c]);
                    my = my.max(slab.max_abs_y[c]);
                    child = next;
                }
            }
        }
    }

    slab.set_exact_xy(slot, ex, ey);
    slab.max_abs_x[slot] = mx;
    slab.max_abs_y[slot] = my;
    slab.set_layout_valid(slot, true);
    slab.solved_col_rev[slot] = slab.col_rev[slot];
    slab.solved_row_rev[slot] = slab.row_rev[slot];
    slab.dirty[slot] = DirtyFlags::NONE;
}

impl UiSlab {
    /// Incrementally solve the layout subtree rooted at `root` within `available` logical pixels.
    ///
    /// Clean subtrees whose inputs and incoming constraints did not change are skipped in O(1);
    /// clean subtrees shifted by an exact 1/64-px delta are translated in-place without
    /// re-running flex math. Warm calls perform zero heap allocations.
    pub fn solve(&mut self, root: NodeId, available: (f32, f32)) -> SolveStats {
        let mut stats = SolveStats::default();
        let Some(root_slot) = self.resolve(root) else {
            return stats;
        };
        let avail = (clean_non_neg(available.0), clean_non_neg(available.1));

        measure_node(self, root_slot, avail, &mut stats);

        let root_walk = self.walk[root_slot];
        let ml = clean_non_neg(root_walk.margin.left);
        let mr = clean_non_neg(root_walk.margin.right);
        let mt = clean_non_neg(root_walk.margin.top);
        let mb = clean_non_neg(root_walk.margin.bottom);
        let root_fit = self.fit_size[root_slot];

        let root_w = match root_walk.width {
            Size::Fixed(v) => clamp_axis(v, root_walk.min_width, root_walk.max_width),
            Size::Rel(f) => clamp_axis(
                avail.0 * clean_non_neg(f),
                root_walk.min_width,
                root_walk.max_width,
            ),
            Size::Fill { .. } => clamp_axis(
                (avail.0 - ml - mr).max(0.0),
                root_walk.min_width,
                root_walk.max_width,
            ),
            Size::Fit => root_fit.0,
        };
        let root_h = match root_walk.height {
            Size::Fixed(v) => clamp_axis(v, root_walk.min_height, root_walk.max_height),
            Size::Rel(f) => clamp_axis(
                avail.1 * clean_non_neg(f),
                root_walk.min_height,
                root_walk.max_height,
            ),
            Size::Fill { .. } => clamp_axis(
                (avail.1 - mt - mb).max(0.0),
                root_walk.min_height,
                root_walk.max_height,
            ),
            Size::Fit => root_fit.1,
        };

        place_node(self, root_slot, [ml, mt, root_w, root_h], &mut stats);
        stats
    }

    /// Force a full two-pass re-solve of every node under `root` (bypassing memo hits) while still
    /// reusing all slab scratch buffers for zero warm heap allocations.
    pub fn solve_full(&mut self, root: NodeId, available: (f32, f32)) -> SolveStats {
        let Some(root_slot) = self.resolve(root) else {
            return SolveStats::default();
        };
        let dirty_all = DirtyFlags::ALL;
        let mut cur = root_slot as u32;
        loop {
            let u = cur as usize;
            self.set_layout_valid(u, false);
            self.dirty[u] = dirty_all;
            let fc = self.first_child[u];
            if fc != NONE_SLOT {
                cur = fc;
            } else {
                loop {
                    if cur == root_slot as u32 {
                        return self.solve(root, available);
                    }
                    let ns = self.next_sibling[cur as usize];
                    if ns != NONE_SLOT {
                        cur = ns;
                        break;
                    }
                    cur = self.parent[cur as usize];
                }
            }
        }
    }
}
