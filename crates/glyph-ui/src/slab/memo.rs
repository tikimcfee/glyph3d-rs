//! `col_rev`/`row_rev` subtree memoization, exact 1/64-px translation reuse, and solve telemetry
//! for [`UiSlab`].
//!
//! Adapted from `anomalyco/blood` (`pkg/ui/slab/memo.blood`, `pkg/ui/slab/memo_layout.blood`, and
//! `pkg/ui/view.blood` `col_rev`/`row_rev`, MIT License — see `NOTICE`).

use crate::layout::{Align, Edges, Flow, Walk};

use super::storage::{
    edges_bits_eq, walk_bits_eq, DirtyFlags, NodeId, UiSlab, FLAG_MEMO_COL_READY,
    FLAG_MEMO_ROW_READY, NONE_SLOT,
};

/// Scaling factor (`64.0`) for exact dyadic 1/64-px translation checks (`2^6`).
const EXACT_SCALE: f32 = 64.0;
/// Maximum magnitude (`131072.0 = 2^17`) where multiples of `1/64` stay integer-exact in `f32`
/// (`2^17 * 2^6 = 2^23`, the full 24-bit significand precision limit).
pub(crate) const EXACT_LIMIT: f32 = 131_072.0;

/// Return `true` when `v` is finite, within `[-131072.0, 131072.0]`, and an exact multiple of
/// `1/64` logical pixels so `f32` additions incur zero rounding error.
#[inline]
#[must_use]
pub fn is_exact_64(v: f32) -> bool {
    if !v.is_finite() || !(-EXACT_LIMIT..=EXACT_LIMIT).contains(&v) {
        return false;
    }
    let scaled = v * EXACT_SCALE;
    (scaled as i32) as f32 == scaled
}

/// Telemetry counters returned by [`UiSlab::solve`] and [`UiSlab::solve_full`].
///
/// Allows tests and diagnostics to verify that incremental updates skip clean subtrees rather than
/// re-walking the entire UI tree.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct SolveStats {
    /// Number of nodes evaluated in Pass 1 (measure).
    pub measured_nodes: usize,
    /// Number of nodes evaluated in Pass 2 (place).
    pub placed_nodes: usize,
    /// Clean subtrees skipped in O(1) during Pass 1 (measure).
    pub measure_memo_hits: usize,
    /// Clean subtrees skipped in O(1) during Pass 2 (place) because their incoming rect was unchanged.
    pub place_memo_hits: usize,
    /// Clean subtrees translated in-place during Pass 2 via exact 1/64-px shift reuse.
    pub place_memo_shifts: usize,
}

/// Check whether translating `slot`'s clean subtree from `prev` to `next` by `(dx, dy)` preserves
/// bit-exact IEEE 754 `f32` coordinates across every descendant.
#[inline]
pub(crate) fn can_exact_shift(
    slab: &UiSlab,
    slot: usize,
    prev: [f32; 4],
    next: [f32; 4],
    dx: f32,
    dy: f32,
) -> bool {
    let can_x = dx == 0.0
        || (slab.is_exact_x(slot)
            && is_exact_64(next[0])
            && is_exact_64(prev[0])
            && is_exact_64(dx)
            && dx.abs() + slab.max_abs_x[slot] <= EXACT_LIMIT);
    let can_y = dy == 0.0
        || (slab.is_exact_y(slot)
            && is_exact_64(next[1])
            && is_exact_64(prev[1])
            && is_exact_64(dy)
            && dy.abs() + slab.max_abs_y[slot] <= EXACT_LIMIT);
    can_x && can_y
}

/// Translate `root_slot` and all descendants by `(dx, dy)` in-place using O(1) auxiliary space
/// (zero allocations, zero recursion).
pub(crate) fn translate_subtree(slab: &mut UiSlab, root_slot: usize, dx: f32, dy: f32) {
    let abs_dx = dx.abs();
    let abs_dy = dy.abs();
    let mut cur = root_slot as u32;
    loop {
        let u = cur as usize;
        slab.rect[u][0] += dx;
        slab.rect[u][1] += dy;
        slab.last_placed_rect[u][0] += dx;
        slab.last_placed_rect[u][1] += dy;
        slab.max_abs_x[u] += abs_dx;
        slab.max_abs_y[u] += abs_dy;

        let fc = slab.first_child[u];
        if fc != NONE_SLOT {
            cur = fc;
        } else {
            loop {
                if cur == root_slot as u32 {
                    return;
                }
                let ns = slab.next_sibling[cur as usize];
                if ns != NONE_SLOT {
                    cur = ns;
                    break;
                }
                cur = slab.parent[cur as usize];
            }
        }
    }
}

impl UiSlab {
    /// Synchronize a memoized vertical column container keyed by `rev` (adapted from Blood's
    /// `View.col_rev`).
    ///
    /// When `container` already holds a synced column at revision `rev` with bit-identical `walk`,
    /// `align`, `padding`, and `gap`, `build` is **not** called and the existing children and
    /// layout caches remain untouched (returning `false` for a memo hit).
    ///
    /// Otherwise old children are recycled onto the free list, container properties are updated,
    /// `build(self, container)` populates the new children, the container's dedicated `sync_rev`
    /// is stamped to `rev` (separate from internal structural `col_rev`/`row_rev` counters), and
    /// dirty flags propagate to ancestors (returning `true` for a rebuild).
    #[expect(
        clippy::too_many_arguments,
        reason = "mirrors Blood View.col_rev(rev, box, body) with glyph-ui layout components"
    )]
    pub fn sync_col_rev<F>(
        &mut self,
        container: NodeId,
        rev: u64,
        walk: Walk,
        align: Align,
        padding: Edges,
        gap: f32,
        build: F,
    ) -> bool
    where
        F: FnOnce(&mut Self, NodeId),
    {
        self.sync_rev_container(
            container,
            Flow::Column,
            FLAG_MEMO_COL_READY,
            rev,
            walk,
            align,
            padding,
            gap,
            build,
        )
    }

    /// Synchronize a memoized horizontal row container keyed by `rev` (adapted from Blood's
    /// `View.row_rev`).
    ///
    /// Returns `false` on a memo hit (skipping `build` with zero allocations and keeping the
    /// subtree clean for [`Self::solve`]), or `true` when `rev` or container properties changed
    /// and `build` ran.
    #[expect(
        clippy::too_many_arguments,
        reason = "mirrors Blood View.row_rev(rev, box, body) with glyph-ui layout components"
    )]
    pub fn sync_row_rev<F>(
        &mut self,
        container: NodeId,
        rev: u64,
        walk: Walk,
        align: Align,
        padding: Edges,
        gap: f32,
        build: F,
    ) -> bool
    where
        F: FnOnce(&mut Self, NodeId),
    {
        self.sync_rev_container(
            container,
            Flow::Row,
            FLAG_MEMO_ROW_READY,
            rev,
            walk,
            align,
            padding,
            gap,
            build,
        )
    }

    #[expect(
        clippy::too_many_arguments,
        reason = "shared internal implementation for sync_col_rev and sync_row_rev"
    )]
    fn sync_rev_container<F>(
        &mut self,
        container: NodeId,
        target_flow: Flow,
        ready_flag: u8,
        rev: u64,
        walk: Walk,
        align: Align,
        padding: Edges,
        gap: f32,
        build: F,
    ) -> bool
    where
        F: FnOnce(&mut Self, NodeId),
    {
        let Some(slot) = self.resolve(container) else {
            return false;
        };
        let is_col = target_flow == Flow::Column;
        let ready = (self.flags[slot] & ready_flag) != 0;
        let props_match = self.flow[slot] == target_flow
            && self.align[slot] == align
            && walk_bits_eq(self.walk[slot], walk)
            && edges_bits_eq(self.padding[slot], padding)
            && self.gap[slot].to_bits() == gap.to_bits();

        if ready && self.sync_rev[slot] == rev && props_match {
            return false;
        }

        self.clear_children(container);
        self.flow[slot] = target_flow;
        self.walk[slot] = walk;
        self.align[slot] = align;
        self.padding[slot] = padding;
        self.gap[slot] = gap;

        build(self, container);

        // Stamp the caller's `sync_rev` AFTER `build` (which calls `add_child`, clearing the memo
        // ready bits and bumping internal structural `col_rev`/`row_rev`) so internal mutators
        // can never alias with the caller's revision space.
        self.sync_rev[slot] = rev;
        if is_col {
            self.col_rev[slot] = self.col_rev[slot].wrapping_add(1);
            self.flags[slot] = (self.flags[slot] & !FLAG_MEMO_ROW_READY) | FLAG_MEMO_COL_READY;
        } else {
            self.row_rev[slot] = self.row_rev[slot].wrapping_add(1);
            self.flags[slot] = (self.flags[slot] & !FLAG_MEMO_COL_READY) | FLAG_MEMO_ROW_READY;
        }
        self.set_layout_valid(slot, false);
        self.mark_dirty_upward(
            slot,
            DirtyFlags::SELF
                .union(DirtyFlags::MEASURE)
                .union(DirtyFlags::PLACE),
            DirtyFlags::SUBTREE
                .union(DirtyFlags::MEASURE)
                .union(DirtyFlags::PLACE),
        );
        true
    }
}
