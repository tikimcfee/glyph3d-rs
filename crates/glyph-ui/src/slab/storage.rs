//! Parallel Structure-of-Arrays (SoA) storage, generational [`NodeId`] handles, dirty bitflags,
//! and retained tree mutations for [`UiSlab`].
//!
//! Adapted from `anomalyco/blood` (`pkg/ui/slab/slab.blood`, MIT License — see `NOTICE`).

use serde::{Deserialize, Serialize};

use crate::layout::{Align, Edges, Flow, LayoutNode, Size, SolvedRect, Walk};

/// Internal sentinel for an absent slot index in intrusive SoA tree links.
pub(crate) const NONE_SLOT: u32 = u32::MAX;

/// Per-node internal status flags (separate from public [`DirtyFlags`]).
pub(crate) const FLAG_ALIVE: u8 = 1 << 0;
pub(crate) const FLAG_LAYOUT_VALID: u8 = 1 << 1;
pub(crate) const FLAG_HAS_REL: u8 = 1 << 2;
pub(crate) const FLAG_EXACT_X: u8 = 1 << 3;
pub(crate) const FLAG_EXACT_Y: u8 = 1 << 4;
pub(crate) const FLAG_MEMO_COL_READY: u8 = 1 << 5;
pub(crate) const FLAG_MEMO_ROW_READY: u8 = 1 << 6;

/// Opaque 32-bit generational handle referencing a node stored inside a [`UiSlab`].
///
/// Packs a 20-bit dense slot index (up to `1_048_575` concurrent slots) and a 12-bit non-zero
/// generation counter (`1..=4095`), catching stale handles after removal and slot reuse with zero
/// pointer indirection.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[repr(transparent)]
pub struct NodeId(u32);

impl NodeId {
    const INDEX_BITS: u32 = 20;
    const INDEX_MASK: u32 = (1 << Self::INDEX_BITS) - 1;
    const GEN_SHIFT: u32 = Self::INDEX_BITS;
    pub(crate) const GEN_MAX: u16 = ((1u32 << (32 - Self::INDEX_BITS)) - 1) as u16;

    #[inline]
    pub(crate) const fn from_parts(index: u32, generation: u16) -> Self {
        Self((index & Self::INDEX_MASK) | ((generation as u32) << Self::GEN_SHIFT))
    }

    /// Dense slot index inside the owning [`UiSlab`].
    #[inline]
    #[must_use]
    pub const fn index(self) -> usize {
        (self.0 & Self::INDEX_MASK) as usize
    }

    /// Non-zero generation counter assigned to this handle when its slot was allocated.
    #[inline]
    #[must_use]
    pub const fn generation(self) -> u16 {
        (self.0 >> Self::GEN_SHIFT) as u16
    }

    /// Raw packed `u32` representation.
    #[inline]
    #[must_use]
    pub const fn raw(self) -> u32 {
        self.0
    }
}

#[inline]
pub(crate) const fn next_generation(gen_cur: u16) -> u16 {
    if gen_cur >= NodeId::GEN_MAX {
        1
    } else {
        gen_cur + 1
    }
}

/// Compact per-node dirty bitflags driving incremental Pass-1 (measure) and Pass-2 (place) skips.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[repr(transparent)]
pub struct DirtyFlags(u8);

impl DirtyFlags {
    /// No pending invalidations.
    pub const NONE: Self = Self(0);
    /// This node's own layout constraints or direct child list changed.
    pub const SELF: Self = Self(1 << 0);
    /// Pass-1 (intrinsic / `Fit` measure) is invalidated for this node or a descendant.
    pub const MEASURE: Self = Self(1 << 1);
    /// Pass-2 (placement / child rects) is invalidated for this node or a descendant.
    pub const PLACE: Self = Self(1 << 2);
    /// At least one descendant carries pending dirty state.
    pub const SUBTREE: Self = Self(1 << 3);
    /// All dirty flags combined.
    pub const ALL: Self = Self(Self::SELF.0 | Self::MEASURE.0 | Self::PLACE.0 | Self::SUBTREE.0);

    #[inline]
    #[must_use]
    pub const fn is_empty(self) -> bool {
        self.0 == 0
    }

    #[inline]
    #[must_use]
    pub const fn bits(self) -> u8 {
        self.0
    }

    #[inline]
    #[must_use]
    pub const fn contains(self, other: Self) -> bool {
        (self.0 & other.0) == other.0
    }

    #[inline]
    #[must_use]
    pub const fn intersects(self, other: Self) -> bool {
        (self.0 & other.0) != 0
    }

    #[inline]
    #[must_use]
    pub const fn union(self, other: Self) -> Self {
        Self(self.0 | other.0)
    }

    #[inline]
    pub fn insert(&mut self, other: Self) {
        self.0 |= other.0;
    }

    #[inline]
    pub fn remove(&mut self, other: Self) {
        self.0 &= !other.0;
    }
}

/// Reusable scratch entry for main-axis `Size::Fill` redistribution (matches `layout.rs`).
#[derive(Clone, Copy, Debug)]
pub(crate) struct FillItem {
    pub(crate) weight: f32,
    pub(crate) min: f32,
    pub(crate) max: Option<f32>,
}

#[inline]
pub(crate) fn size_bits_eq(a: Size, b: Size) -> bool {
    match (a, b) {
        (Size::Fixed(x), Size::Fixed(y)) | (Size::Rel(x), Size::Rel(y)) => {
            x.to_bits() == y.to_bits()
        }
        (Size::Fill { weight: x }, Size::Fill { weight: y }) => x.to_bits() == y.to_bits(),
        (Size::Fit, Size::Fit) => true,
        _ => false,
    }
}

#[inline]
pub(crate) fn opt_f32_bits_eq(a: Option<f32>, b: Option<f32>) -> bool {
    match (a, b) {
        (Some(x), Some(y)) => x.to_bits() == y.to_bits(),
        (None, None) => true,
        _ => false,
    }
}

#[inline]
pub(crate) fn edges_bits_eq(a: Edges, b: Edges) -> bool {
    a.top.to_bits() == b.top.to_bits()
        && a.right.to_bits() == b.right.to_bits()
        && a.bottom.to_bits() == b.bottom.to_bits()
        && a.left.to_bits() == b.left.to_bits()
}

#[inline]
pub(crate) fn walk_bits_eq(a: Walk, b: Walk) -> bool {
    size_bits_eq(a.width, b.width)
        && size_bits_eq(a.height, b.height)
        && a.min_width.to_bits() == b.min_width.to_bits()
        && a.min_height.to_bits() == b.min_height.to_bits()
        && opt_f32_bits_eq(a.max_width, b.max_width)
        && opt_f32_bits_eq(a.max_height, b.max_height)
        && edges_bits_eq(a.margin, b.margin)
}

/// Pure-CPU retained Structure-of-Arrays (SoA) 2D UI layout slab.
///
/// Every node attribute lives in a flat parallel `Vec` column indexed by `NodeId::index()`, paired
/// with intrusive sibling links (`parent`, `first_child`, `last_child`, `next_sibling`,
/// `prev_sibling`), per-node `col_rev`/`row_rev` revision stamps, dirty bitflags, and reusable
/// solver scratch buffers.
#[derive(Clone, Debug)]
pub struct UiSlab {
    // Identity & slot lifecycle
    // `generation` keeps per-slot counters across `clear()` (length == high-water slot count) so
    // recycled slots can never alias handles issued before a `clear()`.
    pub(crate) generation: Vec<u16>,
    pub(crate) flags: Vec<u8>,
    pub(crate) free_list: Vec<u32>,
    pub(crate) live_count: usize,

    // Packed UTF-8 node names (Blood `Decl.bytes` + `text_at`/`text_len` pattern)
    pub(crate) name_bytes: Vec<u8>,
    pub(crate) name_at: Vec<u32>,
    pub(crate) name_len: Vec<u32>,

    // Intrusive SoA tree topology
    pub(crate) parent: Vec<u32>,
    pub(crate) first_child: Vec<u32>,
    pub(crate) last_child: Vec<u32>,
    pub(crate) next_sibling: Vec<u32>,
    pub(crate) prev_sibling: Vec<u32>,
    pub(crate) child_count: Vec<u32>,

    // Layout inputs (exact `crate::layout` types)
    pub(crate) walk: Vec<Walk>,
    pub(crate) flow: Vec<Flow>,
    pub(crate) align: Vec<Align>,
    pub(crate) padding: Vec<Edges>,
    pub(crate) gap: Vec<f32>,
    pub(crate) intrinsic: Vec<(f32, f32)>,

    // Layout caches & computed outputs
    pub(crate) fit_size: Vec<(f32, f32)>,
    pub(crate) measured_size: Vec<(f32, f32)>,
    pub(crate) last_measure_avail: Vec<(f32, f32)>,
    pub(crate) solved_main: Vec<f32>,
    pub(crate) rect: Vec<[f32; 4]>,
    pub(crate) last_placed_rect: Vec<[f32; 4]>,
    pub(crate) max_abs_x: Vec<f32>,
    pub(crate) max_abs_y: Vec<f32>,

    // Revision stamps & dirty flags
    pub(crate) col_rev: Vec<u64>,
    pub(crate) row_rev: Vec<u64>,
    pub(crate) solved_col_rev: Vec<u64>,
    pub(crate) solved_row_rev: Vec<u64>,
    /// Caller-owned container revision stamped by `sync_col_rev` / `sync_row_rev` (kept separate
    /// from internal structural `col_rev`/`row_rev` counters so internal mutators cannot alias
    /// with a caller's next revision).
    pub(crate) sync_rev: Vec<u64>,
    pub(crate) dirty: Vec<DirtyFlags>,

    // Reusable solver & removal scratch buffers (0-alloc on warm solves)
    pub(crate) scratch_fill_slots: Vec<u32>,
    pub(crate) scratch_fill_items: Vec<FillItem>,
    pub(crate) scratch_fill_results: Vec<f32>,
    pub(crate) scratch_fill_frozen: Vec<bool>,
    pub(crate) scratch_fill_active: Vec<(usize, f32, f32)>,
    pub(crate) scratch_stack: Vec<u32>,
}

impl Default for UiSlab {
    fn default() -> Self {
        Self::new()
    }
}

impl UiSlab {
    /// Create an empty [`UiSlab`] with no initial heap allocation.
    #[must_use]
    pub fn new() -> Self {
        Self::with_capacity(0)
    }

    /// Create an empty [`UiSlab`] pre-sized for `nodes` slots.
    #[must_use]
    pub fn with_capacity(nodes: usize) -> Self {
        let scratch = nodes.min(64);
        Self {
            generation: Vec::with_capacity(nodes),
            flags: Vec::with_capacity(nodes),
            free_list: Vec::new(),
            live_count: 0,
            name_bytes: Vec::with_capacity(nodes.saturating_mul(12)),
            name_at: Vec::with_capacity(nodes),
            name_len: Vec::with_capacity(nodes),
            parent: Vec::with_capacity(nodes),
            first_child: Vec::with_capacity(nodes),
            last_child: Vec::with_capacity(nodes),
            next_sibling: Vec::with_capacity(nodes),
            prev_sibling: Vec::with_capacity(nodes),
            child_count: Vec::with_capacity(nodes),
            walk: Vec::with_capacity(nodes),
            flow: Vec::with_capacity(nodes),
            align: Vec::with_capacity(nodes),
            padding: Vec::with_capacity(nodes),
            gap: Vec::with_capacity(nodes),
            intrinsic: Vec::with_capacity(nodes),
            fit_size: Vec::with_capacity(nodes),
            measured_size: Vec::with_capacity(nodes),
            last_measure_avail: Vec::with_capacity(nodes),
            solved_main: Vec::with_capacity(nodes),
            rect: Vec::with_capacity(nodes),
            last_placed_rect: Vec::with_capacity(nodes),
            max_abs_x: Vec::with_capacity(nodes),
            max_abs_y: Vec::with_capacity(nodes),
            col_rev: Vec::with_capacity(nodes),
            row_rev: Vec::with_capacity(nodes),
            solved_col_rev: Vec::with_capacity(nodes),
            solved_row_rev: Vec::with_capacity(nodes),
            sync_rev: Vec::with_capacity(nodes),
            dirty: Vec::with_capacity(nodes),
            scratch_fill_slots: Vec::with_capacity(scratch),
            scratch_fill_items: Vec::with_capacity(scratch),
            scratch_fill_results: Vec::with_capacity(scratch),
            scratch_fill_frozen: Vec::with_capacity(scratch),
            scratch_fill_active: Vec::with_capacity(scratch),
            scratch_stack: Vec::with_capacity(scratch),
        }
    }

    /// Clear all live nodes while retaining every backing column and scratch capacity for reuse.
    ///
    /// Previously issued [`NodeId`] handles are invalidated by advancing every live slot's
    /// persistent generation counter (slots already on `free_list` had their generation bumped on
    /// removal), ensuring no handle issued before `clear()` can alias a slot allocated afterwards.
    pub fn clear(&mut self) {
        for (slot, &flag) in self.flags.iter().enumerate() {
            if (flag & FLAG_ALIVE) != 0 {
                self.generation[slot] = next_generation(self.generation[slot]);
            }
        }
        self.flags.clear();
        self.free_list.clear();
        self.live_count = 0;
        self.name_bytes.clear();
        self.name_at.clear();
        self.name_len.clear();
        self.parent.clear();
        self.first_child.clear();
        self.last_child.clear();
        self.next_sibling.clear();
        self.prev_sibling.clear();
        self.child_count.clear();
        self.walk.clear();
        self.flow.clear();
        self.align.clear();
        self.padding.clear();
        self.gap.clear();
        self.intrinsic.clear();
        self.fit_size.clear();
        self.measured_size.clear();
        self.last_measure_avail.clear();
        self.solved_main.clear();
        self.rect.clear();
        self.last_placed_rect.clear();
        self.max_abs_x.clear();
        self.max_abs_y.clear();
        self.col_rev.clear();
        self.row_rev.clear();
        self.solved_col_rev.clear();
        self.solved_row_rev.clear();
        self.sync_rev.clear();
        self.dirty.clear();
    }

    /// Number of currently live nodes in the slab.
    #[inline]
    #[must_use]
    pub fn len(&self) -> usize {
        self.live_count
    }

    /// True when the slab contains no live nodes.
    #[inline]
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.live_count == 0
    }

    /// Total allocated slot count (live + recycled free-list slots).
    #[inline]
    #[must_use]
    pub fn slot_count(&self) -> usize {
        self.flags.len()
    }

    /// Resolve a generational [`NodeId`] to its dense slot index if it is currently live.
    #[inline]
    pub(crate) fn resolve(&self, id: NodeId) -> Option<usize> {
        let idx = id.index();
        if idx < self.flags.len()
            && (self.flags[idx] & FLAG_ALIVE) != 0
            && self.generation[idx] == id.generation()
        {
            Some(idx)
        } else {
            None
        }
    }

    #[inline]
    pub(crate) fn handle_of(&self, slot: usize) -> NodeId {
        NodeId::from_parts(slot as u32, self.generation[slot])
    }

    /// Return whether `id` points to a live node in this slab.
    #[inline]
    #[must_use]
    pub fn is_alive(&self, id: NodeId) -> bool {
        self.resolve(id).is_some()
    }

    /// Spawn a node with default container settings (`Flow::Row`, `Align::Start`, zero padding/gap/intrinsic).
    pub fn spawn(&mut self, name: &str, walk: Walk) -> NodeId {
        self.spawn_node(
            name,
            walk,
            Flow::Row,
            Align::Start,
            Edges::default(),
            0.0,
            (0.0, 0.0),
        )
    }

    /// Spawn a node with all layout parameters specified.
    #[expect(
        clippy::too_many_arguments,
        reason = "mirrors all LayoutNode fields directly into flat SoA columns"
    )]
    pub fn spawn_node(
        &mut self,
        name: &str,
        walk: Walk,
        flow: Flow,
        align: Align,
        padding: Edges,
        gap: f32,
        intrinsic: (f32, f32),
    ) -> NodeId {
        let (name_at, name_len) = if name.is_empty() {
            (0u32, 0u32)
        } else {
            let at = self.name_bytes.len() as u32;
            self.name_bytes.extend_from_slice(name.as_bytes());
            (at, name.len() as u32)
        };
        let init_flags = FLAG_ALIVE
            | if matches!(walk.width, Size::Rel(_)) || matches!(walk.height, Size::Rel(_)) {
                FLAG_HAS_REL
            } else {
                0
            };
        let init_dirty = DirtyFlags::SELF
            .union(DirtyFlags::MEASURE)
            .union(DirtyFlags::PLACE);

        if let Some(reused) = self.free_list.pop() {
            let idx = reused as usize;
            self.flags[idx] = init_flags;
            self.name_at[idx] = name_at;
            self.name_len[idx] = name_len;
            self.parent[idx] = NONE_SLOT;
            self.first_child[idx] = NONE_SLOT;
            self.last_child[idx] = NONE_SLOT;
            self.next_sibling[idx] = NONE_SLOT;
            self.prev_sibling[idx] = NONE_SLOT;
            self.child_count[idx] = 0;
            self.walk[idx] = walk;
            self.flow[idx] = flow;
            self.align[idx] = align;
            self.padding[idx] = padding;
            self.gap[idx] = gap;
            self.intrinsic[idx] = intrinsic;
            self.fit_size[idx] = (0.0, 0.0);
            self.measured_size[idx] = (0.0, 0.0);
            self.last_measure_avail[idx] = (0.0, 0.0);
            self.solved_main[idx] = 0.0;
            self.rect[idx] = [0.0; 4];
            self.last_placed_rect[idx] = [0.0; 4];
            self.max_abs_x[idx] = 0.0;
            self.max_abs_y[idx] = 0.0;
            self.col_rev[idx] = 0;
            self.row_rev[idx] = 0;
            self.solved_col_rev[idx] = 0;
            self.solved_row_rev[idx] = 0;
            self.sync_rev[idx] = 0;
            self.dirty[idx] = init_dirty;
            self.live_count += 1;
            return self.handle_of(idx);
        }

        let idx = self.flags.len();
        assert!(
            idx <= NodeId::INDEX_MASK as usize,
            "UiSlab node slot capacity (2^20 - 1) exceeded"
        );
        let generation = if idx < self.generation.len() {
            self.generation[idx]
        } else {
            self.generation.push(1);
            1
        };
        self.flags.push(init_flags);
        self.name_at.push(name_at);
        self.name_len.push(name_len);
        self.parent.push(NONE_SLOT);
        self.first_child.push(NONE_SLOT);
        self.last_child.push(NONE_SLOT);
        self.next_sibling.push(NONE_SLOT);
        self.prev_sibling.push(NONE_SLOT);
        self.child_count.push(0);
        self.walk.push(walk);
        self.flow.push(flow);
        self.align.push(align);
        self.padding.push(padding);
        self.gap.push(gap);
        self.intrinsic.push(intrinsic);
        self.fit_size.push((0.0, 0.0));
        self.measured_size.push((0.0, 0.0));
        self.last_measure_avail.push((0.0, 0.0));
        self.solved_main.push(0.0);
        self.rect.push([0.0; 4]);
        self.last_placed_rect.push([0.0; 4]);
        self.max_abs_x.push(0.0);
        self.max_abs_y.push(0.0);
        self.col_rev.push(0);
        self.row_rev.push(0);
        self.solved_col_rev.push(0);
        self.solved_row_rev.push(0);
        self.sync_rev.push(0);
        self.dirty.push(init_dirty);
        self.live_count += 1;
        NodeId::from_parts(idx as u32, generation)
    }

    /// Build a new [`UiSlab`] directly from a [`LayoutNode`] tree, returning `(slab, root_id)`.
    #[must_use]
    pub fn from_layout_node(root: &LayoutNode) -> (Self, NodeId) {
        fn count_nodes(node: &LayoutNode) -> usize {
            1 + node.children.iter().map(count_nodes).sum::<usize>()
        }
        let mut slab = Self::with_capacity(count_nodes(root));
        let root_id = slab.insert_layout_tree(root);
        (slab, root_id)
    }

    /// Insert a [`LayoutNode`] subtree into this slab and return its root [`NodeId`].
    pub fn insert_layout_tree(&mut self, node: &LayoutNode) -> NodeId {
        let id = self.spawn_node(
            &node.id,
            node.walk,
            node.flow,
            node.align,
            node.padding,
            node.gap,
            node.intrinsic,
        );
        for child in &node.children {
            let child_id = self.insert_layout_tree(child);
            self.add_child(id, child_id);
        }
        id
    }

    /// Unlink `child_slot` from its current parent (if any) and dirty the former parent.
    pub(crate) fn unlink_from_parent(&mut self, child_slot: usize) {
        let p = self.parent[child_slot];
        if p == NONE_SLOT {
            return;
        }
        let p_idx = p as usize;
        let prev = self.prev_sibling[child_slot];
        let next = self.next_sibling[child_slot];
        if prev != NONE_SLOT {
            self.next_sibling[prev as usize] = next;
        } else {
            self.first_child[p_idx] = next;
        }
        if next != NONE_SLOT {
            self.prev_sibling[next as usize] = prev;
        } else {
            self.last_child[p_idx] = prev;
        }
        self.parent[child_slot] = NONE_SLOT;
        self.prev_sibling[child_slot] = NONE_SLOT;
        self.next_sibling[child_slot] = NONE_SLOT;
        self.child_count[p_idx] = self.child_count[p_idx].saturating_sub(1);
        self.flags[p_idx] &= !(FLAG_MEMO_COL_READY | FLAG_MEMO_ROW_READY);
        self.col_rev[p_idx] = self.col_rev[p_idx].wrapping_add(1);
        self.row_rev[p_idx] = self.row_rev[p_idx].wrapping_add(1);
        self.mark_dirty_upward(
            p_idx,
            DirtyFlags::SELF
                .union(DirtyFlags::MEASURE)
                .union(DirtyFlags::PLACE),
            DirtyFlags::SUBTREE
                .union(DirtyFlags::MEASURE)
                .union(DirtyFlags::PLACE),
        );
    }

    /// Append `child` as the last child of `parent`.
    ///
    /// Detaches `child` from any previous parent first. Returns `false` if either handle is stale
    /// or if attaching `child` would create a cycle.
    pub fn add_child(&mut self, parent: NodeId, child: NodeId) -> bool {
        let (Some(p_idx), Some(c_idx)) = (self.resolve(parent), self.resolve(child)) else {
            return false;
        };
        if p_idx == c_idx {
            return false;
        }
        // Reject ancestor cycles (`child` cannot already be an ancestor of `parent`).
        let mut cursor = self.parent[p_idx];
        while cursor != NONE_SLOT {
            if cursor as usize == c_idx {
                return false;
            }
            cursor = self.parent[cursor as usize];
        }

        if self.parent[c_idx] != NONE_SLOT {
            self.unlink_from_parent(c_idx);
        }

        let p_u32 = p_idx as u32;
        let c_u32 = c_idx as u32;
        self.parent[c_idx] = p_u32;
        let tail = self.last_child[p_idx];
        if tail == NONE_SLOT {
            self.first_child[p_idx] = c_u32;
            self.last_child[p_idx] = c_u32;
        } else {
            self.next_sibling[tail as usize] = c_u32;
            self.prev_sibling[c_idx] = tail;
            self.last_child[p_idx] = c_u32;
        }
        self.child_count[p_idx] += 1;
        self.flags[p_idx] &= !(FLAG_MEMO_COL_READY | FLAG_MEMO_ROW_READY);
        self.col_rev[p_idx] = self.col_rev[p_idx].wrapping_add(1);
        self.row_rev[p_idx] = self.row_rev[p_idx].wrapping_add(1);
        self.mark_dirty_upward(
            p_idx,
            DirtyFlags::SELF
                .union(DirtyFlags::MEASURE)
                .union(DirtyFlags::PLACE),
            DirtyFlags::SUBTREE
                .union(DirtyFlags::MEASURE)
                .union(DirtyFlags::PLACE),
        );
        true
    }

    /// Iteratively free `root_slot` and all its descendants onto `free_list`.
    pub(crate) fn free_subtree_slots(&mut self, root_slot: usize) {
        self.scratch_stack.clear();
        self.scratch_stack.push(root_slot as u32);
        while let Some(u_u32) = self.scratch_stack.pop() {
            let u = u_u32 as usize;
            let mut c = self.first_child[u];
            while c != NONE_SLOT {
                let next = self.next_sibling[c as usize];
                self.scratch_stack.push(c);
                c = next;
            }
            self.flags[u] = 0;
            self.generation[u] = next_generation(self.generation[u]);
            self.parent[u] = NONE_SLOT;
            self.first_child[u] = NONE_SLOT;
            self.last_child[u] = NONE_SLOT;
            self.next_sibling[u] = NONE_SLOT;
            self.prev_sibling[u] = NONE_SLOT;
            self.child_count[u] = 0;
            self.dirty[u] = DirtyFlags::NONE;
            self.live_count = self.live_count.saturating_sub(1);
            self.free_list.push(u_u32);
        }
    }

    /// Remove `id` and its entire subtree, recycling every freed slot with incremented generations.
    pub fn remove(&mut self, id: NodeId) -> bool {
        let Some(slot) = self.resolve(id) else {
            return false;
        };
        self.unlink_from_parent(slot);
        self.free_subtree_slots(slot);
        true
    }

    /// Remove and recycle all descendants of `parent` while keeping `parent` live.
    pub fn clear_children(&mut self, parent: NodeId) -> bool {
        let Some(p_idx) = self.resolve(parent) else {
            return false;
        };
        if self.first_child[p_idx] == NONE_SLOT {
            return true;
        }
        let mut c = self.first_child[p_idx];
        self.first_child[p_idx] = NONE_SLOT;
        self.last_child[p_idx] = NONE_SLOT;
        self.child_count[p_idx] = 0;
        while c != NONE_SLOT {
            let next = self.next_sibling[c as usize];
            self.parent[c as usize] = NONE_SLOT;
            self.prev_sibling[c as usize] = NONE_SLOT;
            self.next_sibling[c as usize] = NONE_SLOT;
            self.free_subtree_slots(c as usize);
            c = next;
        }
        self.flags[p_idx] &= !(FLAG_MEMO_COL_READY | FLAG_MEMO_ROW_READY);
        self.col_rev[p_idx] = self.col_rev[p_idx].wrapping_add(1);
        self.row_rev[p_idx] = self.row_rev[p_idx].wrapping_add(1);
        self.mark_dirty_upward(
            p_idx,
            DirtyFlags::SELF
                .union(DirtyFlags::MEASURE)
                .union(DirtyFlags::PLACE),
            DirtyFlags::SUBTREE
                .union(DirtyFlags::MEASURE)
                .union(DirtyFlags::PLACE),
        );
        true
    }

    /// Propagate dirty flags from `slot` up to the root, stopping early once an ancestor already
    /// carries all `ancestor_flags`.
    #[inline]
    pub(crate) fn mark_dirty_upward(
        &mut self,
        slot: usize,
        self_flags: DirtyFlags,
        ancestor_flags: DirtyFlags,
    ) {
        self.dirty[slot].insert(self_flags);
        let mut cur = self.parent[slot];
        while cur != NONE_SLOT {
            let idx = cur as usize;
            if self.dirty[idx].contains(ancestor_flags) {
                break;
            }
            self.dirty[idx].insert(ancestor_flags);
            cur = self.parent[idx];
        }
    }

    /// Mark every live node dirty so the next [`Self::solve`] performs a full two-pass solve.
    pub fn invalidate_all(&mut self) {
        let dirty_all = DirtyFlags::SELF
            .union(DirtyFlags::MEASURE)
            .union(DirtyFlags::PLACE)
            .union(DirtyFlags::SUBTREE);
        for (flags, dirty) in self.flags.iter_mut().zip(self.dirty.iter_mut()) {
            if (*flags & FLAG_ALIVE) != 0 {
                *flags &= !FLAG_LAYOUT_VALID;
                *dirty = dirty_all;
            }
        }
    }

    /// Update `id`'s [`Walk`] constraints; no-op when bit-equal.
    pub fn set_walk(&mut self, id: NodeId, walk: Walk) -> bool {
        let Some(slot) = self.resolve(id) else {
            return false;
        };
        let old = self.walk[slot];
        if walk_bits_eq(old, walk) {
            return true;
        }
        let horiz_changed = !size_bits_eq(old.width, walk.width)
            || old.min_width.to_bits() != walk.min_width.to_bits()
            || !opt_f32_bits_eq(old.max_width, walk.max_width)
            || old.margin.left.to_bits() != walk.margin.left.to_bits()
            || old.margin.right.to_bits() != walk.margin.right.to_bits();
        let vert_changed = !size_bits_eq(old.height, walk.height)
            || old.min_height.to_bits() != walk.min_height.to_bits()
            || !opt_f32_bits_eq(old.max_height, walk.max_height)
            || old.margin.top.to_bits() != walk.margin.top.to_bits()
            || old.margin.bottom.to_bits() != walk.margin.bottom.to_bits();
        self.walk[slot] = walk;
        if horiz_changed {
            self.row_rev[slot] = self.row_rev[slot].wrapping_add(1);
        }
        if vert_changed {
            self.col_rev[slot] = self.col_rev[slot].wrapping_add(1);
        }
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

    /// Update `id`'s [`Flow`] direction; no-op when unchanged.
    pub fn set_flow(&mut self, id: NodeId, flow: Flow) -> bool {
        let Some(slot) = self.resolve(id) else {
            return false;
        };
        if self.flow[slot] == flow {
            return true;
        }
        self.flow[slot] = flow;
        self.col_rev[slot] = self.col_rev[slot].wrapping_add(1);
        self.row_rev[slot] = self.row_rev[slot].wrapping_add(1);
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

    /// Update `id`'s [`Align`] mode; no-op when unchanged.
    ///
    /// Because alignment affects placement (Pass 2) and never intrinsic sizing (Pass 1), only
    /// placement dirty flags are propagated.
    pub fn set_align(&mut self, id: NodeId, align: Align) -> bool {
        let Some(slot) = self.resolve(id) else {
            return false;
        };
        if self.align[slot] == align {
            return true;
        }
        self.align[slot] = align;
        match self.flow[slot] {
            Flow::Row => self.col_rev[slot] = self.col_rev[slot].wrapping_add(1),
            Flow::Column => self.row_rev[slot] = self.row_rev[slot].wrapping_add(1),
            Flow::Overlay => {
                self.col_rev[slot] = self.col_rev[slot].wrapping_add(1);
                self.row_rev[slot] = self.row_rev[slot].wrapping_add(1);
            }
        }
        self.mark_dirty_upward(
            slot,
            DirtyFlags::SELF.union(DirtyFlags::PLACE),
            DirtyFlags::SUBTREE.union(DirtyFlags::PLACE),
        );
        true
    }

    /// Update `id`'s [`Edges`] padding; no-op when bit-equal.
    pub fn set_padding(&mut self, id: NodeId, padding: Edges) -> bool {
        let Some(slot) = self.resolve(id) else {
            return false;
        };
        let old = self.padding[slot];
        if edges_bits_eq(old, padding) {
            return true;
        }
        if old.left.to_bits() != padding.left.to_bits()
            || old.right.to_bits() != padding.right.to_bits()
        {
            self.row_rev[slot] = self.row_rev[slot].wrapping_add(1);
        }
        if old.top.to_bits() != padding.top.to_bits()
            || old.bottom.to_bits() != padding.bottom.to_bits()
        {
            self.col_rev[slot] = self.col_rev[slot].wrapping_add(1);
        }
        self.padding[slot] = padding;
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

    /// Update `id`'s inter-child gap; no-op when bit-equal.
    pub fn set_gap(&mut self, id: NodeId, gap: f32) -> bool {
        let Some(slot) = self.resolve(id) else {
            return false;
        };
        if self.gap[slot].to_bits() == gap.to_bits() {
            return true;
        }
        self.gap[slot] = gap;
        match self.flow[slot] {
            Flow::Row => self.row_rev[slot] = self.row_rev[slot].wrapping_add(1),
            Flow::Column => self.col_rev[slot] = self.col_rev[slot].wrapping_add(1),
            Flow::Overlay => {
                self.row_rev[slot] = self.row_rev[slot].wrapping_add(1);
                self.col_rev[slot] = self.col_rev[slot].wrapping_add(1);
            }
        }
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

    /// Update `id`'s intrinsic content size `(w, h)`; no-op when bit-equal.
    pub fn set_intrinsic(&mut self, id: NodeId, w: f32, h: f32) -> bool {
        let Some(slot) = self.resolve(id) else {
            return false;
        };
        let old = self.intrinsic[slot];
        if old.0.to_bits() == w.to_bits() && old.1.to_bits() == h.to_bits() {
            return true;
        }
        if old.0.to_bits() != w.to_bits() {
            self.row_rev[slot] = self.row_rev[slot].wrapping_add(1);
        }
        if old.1.to_bits() != h.to_bits() {
            self.col_rev[slot] = self.col_rev[slot].wrapping_add(1);
        }
        self.intrinsic[slot] = (w, h);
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

    /// Explicitly set `id`'s column revision stamp, invalidating its subtree when changed.
    pub fn set_col_rev(&mut self, id: NodeId, rev: u64) -> bool {
        let Some(slot) = self.resolve(id) else {
            return false;
        };
        if self.col_rev[slot] == rev {
            return true;
        }
        self.col_rev[slot] = rev;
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

    /// Explicitly set `id`'s row revision stamp, invalidating its subtree when changed.
    pub fn set_row_rev(&mut self, id: NodeId, rev: u64) -> bool {
        let Some(slot) = self.resolve(id) else {
            return false;
        };
        if self.row_rev[slot] == rev {
            return true;
        }
        self.row_rev[slot] = rev;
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

    /// Increment `id`'s `col_rev` stamp, invalidating its subtree, and return the new stamp.
    pub fn bump_col_rev(&mut self, id: NodeId) -> Option<u64> {
        let slot = self.resolve(id)?;
        let next = self.col_rev[slot].wrapping_add(1);
        self.col_rev[slot] = next;
        self.mark_dirty_upward(
            slot,
            DirtyFlags::SELF
                .union(DirtyFlags::MEASURE)
                .union(DirtyFlags::PLACE),
            DirtyFlags::SUBTREE
                .union(DirtyFlags::MEASURE)
                .union(DirtyFlags::PLACE),
        );
        Some(next)
    }

    /// Increment `id`'s `row_rev` stamp, invalidating its subtree, and return the new stamp.
    pub fn bump_row_rev(&mut self, id: NodeId) -> Option<u64> {
        let slot = self.resolve(id)?;
        let next = self.row_rev[slot].wrapping_add(1);
        self.row_rev[slot] = next;
        self.mark_dirty_upward(
            slot,
            DirtyFlags::SELF
                .union(DirtyFlags::MEASURE)
                .union(DirtyFlags::PLACE),
            DirtyFlags::SUBTREE
                .union(DirtyFlags::MEASURE)
                .union(DirtyFlags::PLACE),
        );
        Some(next)
    }

    /// Return the last solved `[x, y, w, h]` rectangle for `id`, or `None` if `id` is stale.
    #[inline]
    #[must_use]
    pub fn rect(&self, id: NodeId) -> Option<[f32; 4]> {
        self.resolve(id).map(|slot| self.rect[slot])
    }

    /// Return the packed UTF-8 name of `id`, or `None` if `id` is stale.
    #[inline]
    #[must_use]
    pub fn name(&self, id: NodeId) -> Option<&str> {
        let slot = self.resolve(id)?;
        let start = self.name_at[slot] as usize;
        let len = self.name_len[slot] as usize;
        if len == 0 {
            return Some("");
        }
        std::str::from_utf8(&self.name_bytes[start..start + len]).ok()
    }

    /// Find the first live node whose stored name equals `target`.
    #[must_use]
    pub fn find_by_name(&self, target: &str) -> Option<NodeId> {
        let want = target.as_bytes();
        for slot in 0..self.flags.len() {
            if (self.flags[slot] & FLAG_ALIVE) == 0 {
                continue;
            }
            let start = self.name_at[slot] as usize;
            let len = self.name_len[slot] as usize;
            if len == want.len() && &self.name_bytes[start..start + len] == want {
                return Some(self.handle_of(slot));
            }
        }
        None
    }

    /// Return `id`'s parent handle, if attached.
    #[inline]
    #[must_use]
    pub fn parent(&self, id: NodeId) -> Option<NodeId> {
        let slot = self.resolve(id)?;
        let p = self.parent[slot];
        (p != NONE_SLOT).then(|| self.handle_of(p as usize))
    }

    /// Return the direct child count of `id` (`0` if stale).
    #[inline]
    #[must_use]
    pub fn child_count(&self, id: NodeId) -> usize {
        self.resolve(id)
            .map_or(0, |slot| self.child_count[slot] as usize)
    }

    /// Return `id`'s [`Walk`] constraints.
    #[inline]
    #[must_use]
    pub fn walk(&self, id: NodeId) -> Option<Walk> {
        self.resolve(id).map(|slot| self.walk[slot])
    }

    /// Return `id`'s [`Flow`] direction.
    #[inline]
    #[must_use]
    pub fn flow(&self, id: NodeId) -> Option<Flow> {
        self.resolve(id).map(|slot| self.flow[slot])
    }

    /// Return `id`'s [`Align`] mode.
    #[inline]
    #[must_use]
    pub fn align(&self, id: NodeId) -> Option<Align> {
        self.resolve(id).map(|slot| self.align[slot])
    }

    /// Return `id`'s [`Edges`] padding.
    #[inline]
    #[must_use]
    pub fn padding(&self, id: NodeId) -> Option<Edges> {
        self.resolve(id).map(|slot| self.padding[slot])
    }

    /// Return `id`'s inter-child gap.
    #[inline]
    #[must_use]
    pub fn gap(&self, id: NodeId) -> Option<f32> {
        self.resolve(id).map(|slot| self.gap[slot])
    }

    /// Return `id`'s intrinsic content size.
    #[inline]
    #[must_use]
    pub fn intrinsic(&self, id: NodeId) -> Option<(f32, f32)> {
        self.resolve(id).map(|slot| self.intrinsic[slot])
    }

    /// Return `id`'s current `col_rev` stamp.
    #[inline]
    #[must_use]
    pub fn col_rev(&self, id: NodeId) -> Option<u64> {
        self.resolve(id).map(|slot| self.col_rev[slot])
    }

    /// Return `id`'s current `row_rev` stamp.
    #[inline]
    #[must_use]
    pub fn row_rev(&self, id: NodeId) -> Option<u64> {
        self.resolve(id).map(|slot| self.row_rev[slot])
    }

    /// Return `id`'s pending [`DirtyFlags`].
    #[inline]
    #[must_use]
    pub fn dirty_flags(&self, id: NodeId) -> Option<DirtyFlags> {
        self.resolve(id).map(|slot| self.dirty[slot])
    }

    /// Materialize pre-order [`SolvedRect`] entries for the subtree rooted at `root`, matching the
    /// exact traversal order of [`crate::layout::solve_layout`].
    #[must_use]
    pub fn solved_rects(&self, root: NodeId) -> Vec<SolvedRect> {
        let Some(root_slot) = self.resolve(root) else {
            return Vec::new();
        };
        let mut out = Vec::with_capacity(self.live_count);
        let mut cur = root_slot as u32;
        loop {
            let u = cur as usize;
            let start = self.name_at[u] as usize;
            let len = self.name_len[u] as usize;
            let id = if len == 0 {
                String::new()
            } else {
                std::str::from_utf8(&self.name_bytes[start..start + len])
                    .unwrap_or("")
                    .to_owned()
            };
            out.push(SolvedRect {
                id,
                rect: self.rect[u],
            });
            let fc = self.first_child[u];
            if fc != NONE_SLOT {
                cur = fc;
            } else {
                loop {
                    if cur == root_slot as u32 {
                        return out;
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

    /// Write pre-order `(NodeId, [x, y, w, h])` pairs for the subtree rooted at `root` into `out`
    /// (clearing `out` first), performing zero heap allocations when `out` has capacity.
    pub fn write_rects_into(&self, root: NodeId, out: &mut Vec<(NodeId, [f32; 4])>) {
        out.clear();
        let Some(root_slot) = self.resolve(root) else {
            return;
        };
        let mut cur = root_slot as u32;
        loop {
            let u = cur as usize;
            out.push((self.handle_of(u), self.rect[u]));
            let fc = self.first_child[u];
            if fc != NONE_SLOT {
                cur = fc;
            } else {
                loop {
                    if cur == root_slot as u32 {
                        return;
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

    // Internal flag accessors used by layout.rs and memo.rs.

    #[inline]
    pub(crate) fn is_layout_valid(&self, slot: usize) -> bool {
        (self.flags[slot] & FLAG_LAYOUT_VALID) != 0
    }

    #[inline]
    pub(crate) fn set_layout_valid(&mut self, slot: usize, valid: bool) {
        if valid {
            self.flags[slot] |= FLAG_LAYOUT_VALID;
        } else {
            self.flags[slot] &= !FLAG_LAYOUT_VALID;
        }
    }

    #[inline]
    pub(crate) fn has_rel(&self, slot: usize) -> bool {
        (self.flags[slot] & FLAG_HAS_REL) != 0
    }

    #[inline]
    pub(crate) fn set_has_rel(&mut self, slot: usize, has_rel: bool) {
        if has_rel {
            self.flags[slot] |= FLAG_HAS_REL;
        } else {
            self.flags[slot] &= !FLAG_HAS_REL;
        }
    }

    #[inline]
    pub(crate) fn is_exact_x(&self, slot: usize) -> bool {
        (self.flags[slot] & FLAG_EXACT_X) != 0
    }

    #[inline]
    pub(crate) fn is_exact_y(&self, slot: usize) -> bool {
        (self.flags[slot] & FLAG_EXACT_Y) != 0
    }

    #[inline]
    pub(crate) fn set_exact_xy(&mut self, slot: usize, exact_x: bool, exact_y: bool) {
        self.flags[slot] &= !(FLAG_EXACT_X | FLAG_EXACT_Y);
        if exact_x {
            self.flags[slot] |= FLAG_EXACT_X;
        }
        if exact_y {
            self.flags[slot] |= FLAG_EXACT_Y;
        }
    }
}
