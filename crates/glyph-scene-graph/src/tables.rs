//! The node tables: a pool of rows behind generation handles, the tree's
//! topology in depth-first order, and one dirty set per table.
//!
//! **Handles.** A [`NodeHandle`] is an index plus the generation the slot had
//! when the handle was issued (slotmap's scheme; Weissflog, "Handles are the
//! better pointers", 2018). Freeing bumps the slot's generation, so every
//! handle to the old occupant is refused with [`NodeError::Stale`] — before
//! the slot is reused and after. A slot whose generation would wrap is
//! retired, never reused. Nothing on the GPU is keyed by pool slot (the
//! renderer uploads rows keyed by its own tables: group rows, face and
//! region instances), so a freed slot is reusable at once.
//!
//! **Topology.** Parent, first/last child and sibling links per node, and a
//! depth-first (pre-order) ORDER the CPU keeps, so any node's subtree is the
//! contiguous range `pos[n] .. pos[n] + size[n]` of it. A structural edit
//! (insert, remove, reparent) marks the order stale and the next
//! [`NodeTables::resolve_frame`] rebuilds it in one O(n) walk — measured at
//! ~0.3 ms for the 102k-node Linux tree (`resolve-bench`); a later step can
//! splice instead if structure ever changes per frame. Children keep their
//! insertion order, so a rebuild moves only what the edit moved.
//!
//! **Tables.** `local` (a [`Similarity`], 32 B), `post` (the non-inherited
//! per-axis scale, 16 B), `appearance` (tint, alpha, blend, 32 B), the
//! output group row, and `world` (the composed similarity and inherited
//! alpha, written by the resolve alone). Each input has its own setter, so
//! a transform write cannot touch a node's appearance and an appearance
//! write cannot touch its transform — the library probe's E4, where one
//! writer owned the whole group row and an animation erased every tint and
//! hide it crossed.
//!
//! **Per frame.** [`NodeTables::resolve_frame`] takes every node a setter
//! marked, covers the union of their subtrees as merged depth-first RANGES,
//! and resolves exactly those nodes into the world table: a node's world is
//! its parent's composed with its local row, top-down (`acc = acc ∘ child`
//! from the root), so a world translation is summed root first, as
//! bevy_transform sums it, and every node gets the bits [`NodeTables::world`]
//! composes from its chain. The returned [`FramePlan`] names the ranges, so
//! the renderer rebuilds and uploads only what derives from a resolved node
//! (2026-10-26: before, the ranges drove a GPU compute pass and the host
//! uploaded the dirty input rows instead). Nothing marked, nothing resolved.

use std::collections::VecDeque;
use std::fmt;

use crate::dirty::DirtyBits;
use crate::transform::{Appearance, PostScale, Similarity};

/// "No node" / "no group row" in a u32 lane.
pub const NONE: u32 = u32::MAX;
/// The longest parent chain [`NodeTables::world`] walks (reparenting refuses
/// a cycle; this caps the walk regardless). The Linux tree is 11 deep below
/// its root.
pub const MAX_DEPTH: u32 = 64;

/// An index into the node pool plus the generation it was issued at.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct NodeHandle {
    index: u32,
    generation: u32,
}

impl NodeHandle {
    /// The row this node occupies in every table (local, world, appearance…).
    pub fn index(self) -> u32 {
        self.index
    }
    pub fn generation(self) -> u32 {
        self.generation
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum NodeError {
    /// The handle's node was freed (its slot may since hold another node).
    Stale(NodeHandle),
    /// The reparent would make a node its own ancestor.
    Cycle {
        node: NodeHandle,
        parent: NodeHandle,
    },
}

impl fmt::Display for NodeError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            NodeError::Stale(h) => write!(f, "stale node handle {}v{}", h.index, h.generation),
            NodeError::Cycle { node, parent } => {
                write!(
                    f,
                    "reparenting node {} under {} would make a cycle",
                    node.index, parent.index
                )
            }
        }
    }
}

impl std::error::Error for NodeError {}

/// What one frame resolved; produced (and the marks cleared) by
/// [`NodeTables::resolve_frame`].
#[derive(Clone, Debug, Default, PartialEq)]
pub struct FramePlan {
    /// Depth-first `(start, len)` ranges resolved, ascending, disjoint and
    /// non-adjacent: positions into [`NodeTables::order_rows`].
    pub ranges: Vec<(u32, u32)>,
    /// Sum of the ranges' lengths: the nodes resolved.
    pub resolved: u32,
}

impl FramePlan {
    pub fn is_empty(&self) -> bool {
        self.resolved == 0
    }

    /// The pool slots resolved, in depth-first order (parents first).
    pub fn slots<'a>(&'a self, t: &'a NodeTables) -> impl Iterator<Item = u32> + 'a {
        self.ranges
            .iter()
            .flat_map(move |&(s, n)| t.order[s as usize..(s + n) as usize].iter().copied())
    }
}

#[derive(Clone, Debug)]
pub struct NodeTables {
    generation: Vec<u32>,
    alive: Vec<bool>,
    free: VecDeque<u32>,
    live: u32,

    parent: Vec<u32>,
    first_child: Vec<u32>,
    last_child: Vec<u32>,
    next_sibling: Vec<u32>,
    prev_sibling: Vec<u32>,
    roots: Vec<u32>,
    group_row: Vec<u32>,

    order: Vec<u32>,
    pos: Vec<u32>,
    size: Vec<u32>,
    order_stale: bool,

    local: Vec<Similarity>,
    post: Vec<PostScale>,
    appearance: Vec<Appearance>,
    /// Each slot's world and inherited alpha as its last resolve left them
    /// (`resolve_frame`, `resolve_subtrees`).
    world: Vec<(Similarity, f32)>,

    /// Nodes whose subtrees the next resolve must cover.
    dirty: DirtyBits,
}

impl Default for NodeTables {
    fn default() -> Self {
        Self::new()
    }
}

impl NodeTables {
    pub fn new() -> Self {
        Self {
            generation: Vec::new(),
            alive: Vec::new(),
            free: VecDeque::new(),
            live: 0,
            parent: Vec::new(),
            first_child: Vec::new(),
            last_child: Vec::new(),
            next_sibling: Vec::new(),
            prev_sibling: Vec::new(),
            roots: Vec::new(),
            group_row: Vec::new(),
            order: Vec::new(),
            pos: Vec::new(),
            size: Vec::new(),
            order_stale: false,
            local: Vec::new(),
            post: Vec::new(),
            appearance: Vec::new(),
            world: Vec::new(),
            dirty: DirtyBits::default(),
        }
    }

    /// Pool slots ever allocated (live or free): every table's row count.
    pub fn slot_count(&self) -> u32 {
        self.alive.len() as u32
    }

    pub fn live_count(&self) -> u32 {
        self.live
    }

    pub fn is_live(&self, h: NodeHandle) -> bool {
        let i = h.index as usize;
        i < self.alive.len() && self.alive[i] && self.generation[i] == h.generation
    }

    fn check(&self, h: NodeHandle) -> Result<usize, NodeError> {
        if self.is_live(h) {
            Ok(h.index as usize)
        } else {
            Err(NodeError::Stale(h))
        }
    }

    /// A new node under `parent` (a root when None), appended after its
    /// siblings, with the given rows and no group row.
    pub fn insert(
        &mut self,
        parent: Option<NodeHandle>,
        local: Similarity,
        appearance: Appearance,
    ) -> Result<NodeHandle, NodeError> {
        let p = match parent {
            Some(h) => self.check(h)? as u32,
            None => NONE,
        };
        let index = match self.free.pop_front() {
            Some(i) => i,
            None => {
                let i = self.alive.len() as u32;
                self.generation.push(0);
                self.alive.push(false);
                self.parent.push(NONE);
                self.first_child.push(NONE);
                self.last_child.push(NONE);
                self.next_sibling.push(NONE);
                self.prev_sibling.push(NONE);
                self.group_row.push(NONE);
                self.pos.push(NONE);
                self.size.push(0);
                self.local.push(Similarity::IDENTITY);
                self.post.push(PostScale::IDENTITY);
                self.appearance.push(Appearance::IDENTITY);
                self.world.push((Similarity::IDENTITY, 1.0));
                i
            }
        };
        let i = index as usize;
        self.alive[i] = true;
        self.live += 1;
        self.group_row[i] = NONE;
        self.local[i] = local;
        self.post[i] = PostScale::IDENTITY;
        self.appearance[i] = appearance;
        self.link(index, p);
        self.order_stale = true;
        self.dirty.set(index);
        Ok(NodeHandle {
            index,
            generation: self.generation[i],
        })
    }

    fn link(&mut self, n: u32, p: u32) {
        let i = n as usize;
        self.parent[i] = p;
        self.next_sibling[i] = NONE;
        if p == NONE {
            self.prev_sibling[i] = NONE;
            self.roots.push(n);
            return;
        }
        let pi = p as usize;
        let last = self.last_child[pi];
        self.prev_sibling[i] = last;
        if last == NONE {
            self.first_child[pi] = n;
        } else {
            self.next_sibling[last as usize] = n;
        }
        self.last_child[pi] = n;
    }

    fn unlink(&mut self, n: u32) {
        let i = n as usize;
        let p = self.parent[i];
        if p == NONE {
            let at = self
                .roots
                .iter()
                .position(|&r| r == n)
                .expect("a root is in the root list");
            self.roots.remove(at);
        } else {
            let (prev, next) = (self.prev_sibling[i], self.next_sibling[i]);
            let pi = p as usize;
            if prev == NONE {
                self.first_child[pi] = next;
            } else {
                self.next_sibling[prev as usize] = next;
            }
            if next == NONE {
                self.last_child[pi] = prev;
            } else {
                self.prev_sibling[next as usize] = prev;
            }
        }
        self.parent[i] = NONE;
        self.prev_sibling[i] = NONE;
        self.next_sibling[i] = NONE;
    }

    /// Free `h` and its whole subtree; returns how many nodes went. Every
    /// handle to them is stale from here on; their slots are free for reuse.
    pub fn remove(&mut self, h: NodeHandle) -> Result<usize, NodeError> {
        let root = self.check(h)? as u32;
        self.unlink(root);
        let mut stack = vec![root];
        let mut freed = 0;
        while let Some(n) = stack.pop() {
            let i = n as usize;
            let mut c = self.first_child[i];
            while c != NONE {
                stack.push(c);
                c = self.next_sibling[c as usize];
            }
            self.alive[i] = false;
            self.first_child[i] = NONE;
            self.last_child[i] = NONE;
            self.parent[i] = NONE;
            self.next_sibling[i] = NONE;
            self.prev_sibling[i] = NONE;
            self.pos[i] = NONE;
            self.live -= 1;
            freed += 1;
            match self.generation[i].checked_add(1) {
                Some(g) if g != u32::MAX => {
                    self.generation[i] = g;
                    self.free.push_back(n);
                }
                // Retired: a wrapped generation could match a handle from
                // four billion frees ago.
                _ => self.generation[i] = u32::MAX,
            }
        }
        self.order_stale = true;
        Ok(freed)
    }

    /// Move `h` (with its subtree) under `parent` (a root when None),
    /// keeping its LOCAL transform, so its world transform follows the new
    /// parent (bevy's `set_parent`, not `set_parent_in_place`).
    pub fn reparent(&mut self, h: NodeHandle, parent: Option<NodeHandle>) -> Result<(), NodeError> {
        let n = self.check(h)? as u32;
        let p = match parent {
            Some(ph) => {
                let p = self.check(ph)? as u32;
                // Refuse a cycle: the new parent may not be h or below it.
                let mut a = p;
                while a != NONE {
                    if a == n {
                        return Err(NodeError::Cycle {
                            node: h,
                            parent: ph,
                        });
                    }
                    a = self.parent[a as usize];
                }
                p
            }
            None => NONE,
        };
        self.unlink(n);
        self.link(n, p);
        self.order_stale = true;
        self.dirty.set(n);
        Ok(())
    }

    pub fn parent(&self, h: NodeHandle) -> Result<Option<NodeHandle>, NodeError> {
        let i = self.check(h)?;
        let p = self.parent[i];
        Ok((p != NONE).then(|| NodeHandle {
            index: p,
            generation: self.generation[p as usize],
        }))
    }

    pub fn children(&self, h: NodeHandle) -> Result<Vec<NodeHandle>, NodeError> {
        let i = self.check(h)?;
        let mut out = Vec::new();
        let mut c = self.first_child[i];
        while c != NONE {
            out.push(NodeHandle {
                index: c,
                generation: self.generation[c as usize],
            });
            c = self.next_sibling[c as usize];
        }
        Ok(out)
    }

    pub fn local(&self, h: NodeHandle) -> Result<Similarity, NodeError> {
        Ok(self.local[self.check(h)?])
    }

    pub fn post_scale(&self, h: NodeHandle) -> Result<PostScale, NodeError> {
        Ok(self.post[self.check(h)?])
    }

    pub fn appearance(&self, h: NodeHandle) -> Result<Appearance, NodeError> {
        Ok(self.appearance[self.check(h)?])
    }

    pub fn group_row(&self, h: NodeHandle) -> Result<Option<u32>, NodeError> {
        let r = self.group_row[self.check(h)?];
        Ok((r != NONE).then_some(r))
    }

    /// Write the node's local transform: its subtree re-resolves.
    pub fn set_local(&mut self, h: NodeHandle, local: Similarity) -> Result<(), NodeError> {
        let i = self.check(h)?;
        self.local[i] = local;
        self.dirty.set(i as u32);
        Ok(())
    }

    /// Write the node's non-inherited per-axis scale.
    pub fn set_post_scale(&mut self, h: NodeHandle, xyz: [f32; 3]) -> Result<(), NodeError> {
        let i = self.check(h)?;
        self.post[i] = PostScale { xyz, _pad: 0.0 };
        // Only the node's own output row reads it, but that row is rebuilt
        // from the resolve, so the node must be in a range.
        self.dirty.set(i as u32);
        Ok(())
    }

    /// Write the node's appearance: alpha inherits, so its subtree re-resolves.
    pub fn set_appearance(&mut self, h: NodeHandle, a: Appearance) -> Result<(), NodeError> {
        let i = self.check(h)?;
        self.appearance[i] = a;
        self.dirty.set(i as u32);
        Ok(())
    }

    /// Route the node's resolved transform and appearance into row `row` of
    /// an output group table (the renderer's draw rows), or stop (None).
    pub fn set_group_row(&mut self, h: NodeHandle, row: Option<u32>) -> Result<(), NodeError> {
        let i = self.check(h)?;
        self.group_row[i] = row.unwrap_or(NONE);
        self.dirty.set(i as u32);
        Ok(())
    }

    /// Slot `i`'s output group row, if it routes to one.
    pub fn slot_group_row(&self, i: u32) -> Option<u32> {
        let r = self.group_row[i as usize];
        (r != NONE).then_some(r)
    }

    /// The node's world transform and inherited alpha, composed from its
    /// LOCAL rows: the chain is collected node first, then composed TOP-DOWN
    /// from its root (`acc = acc ∘ child`), so a world translation is summed
    /// root first, as bevy_transform sums it. O(depth); the resolve gives
    /// every node these bits at O(1).
    pub fn world(&self, h: NodeHandle) -> Result<(Similarity, f32), NodeError> {
        let i = self.check(h)?;
        let mut chain = [0u32; MAX_DEPTH as usize + 1];
        let mut n = 1;
        chain[0] = i as u32;
        let mut p = self.parent[i];
        while p != NONE && n <= MAX_DEPTH as usize {
            chain[n] = p;
            n += 1;
            p = self.parent[p as usize];
        }
        let top = chain[n - 1] as usize;
        let mut acc = self.local[top];
        let mut alpha = self.appearance[top].tint[3];
        for &c in chain[..n - 1].iter().rev() {
            acc = Similarity::compose(&acc, &self.local[c as usize]);
            alpha *= self.appearance[c as usize].tint[3];
        }
        Ok((acc, alpha))
    }

    /// Resolve every node in the subtrees of `roots` (each node once,
    /// however the subtrees nest), depth-first, into the world table, and
    /// hand `f` each node's slot, output group row, world transform and
    /// inherited alpha: the rows of a move for a reader between frames
    /// (pick, the CPU cull); [`Self::resolve_frame`] resolves the marked
    /// subtrees the same way.
    pub fn resolve_subtrees(
        &mut self,
        roots: &[NodeHandle],
        mut f: impl FnMut(u32, Option<u32>, &Similarity, f32),
    ) {
        self.ensure_order();
        let spans: Vec<(u32, u32)> = roots
            .iter()
            .filter(|h| self.is_live(**h))
            .map(|h| {
                (
                    self.pos[h.index as usize],
                    self.pos[h.index as usize] + self.size[h.index as usize],
                )
            })
            .collect();
        for (s, n) in merge(spans) {
            // Between frames a node above the span may be marked and not
            // yet resolved, so the span's head walks its chain.
            self.resolve_range(s, n, false);
            for p in s..s + n {
                let i = self.order[p as usize] as usize;
                let row = self.group_row[i];
                let (w, a) = &self.world[i];
                f(i as u32, (row != NONE).then_some(row), w, *a);
            }
        }
    }

    /// Resolve depth-first positions `s .. s + n` into the world table, at
    /// O(1) a node: a node's world is its parent's composed with its local
    /// row, and pre-order visits the parent first, so the bits are `world`'s
    /// for every node. A node whose parent lies before the range (its head)
    /// reads the parent's world row when `parent_current` (in a frame
    /// resolve the head's parent is outside every marked subtree, so its row
    /// is as current as its chain), else walks its chain once (`world`).
    fn resolve_range(&mut self, s: u32, n: u32, parent_current: bool) {
        for p in s..s + n {
            let i = self.order[p as usize] as usize;
            let parent = self.parent[i];
            self.world[i] = if parent == NONE {
                (self.local[i], self.appearance[i].tint[3])
            } else if !parent_current && self.pos[parent as usize] < s {
                self.world(NodeHandle {
                    index: i as u32,
                    generation: self.generation[i],
                })
                .expect("an ordered node is live")
            } else {
                let (pw, pa) = self.world[parent as usize];
                (
                    Similarity::compose(&pw, &self.local[i]),
                    pa * self.appearance[i].tint[3],
                )
            };
        }
    }

    /// Slot `i`'s world and inherited alpha as its last resolve left them:
    /// current for every live node after [`Self::resolve_frame`].
    pub fn resolved_world(&self, i: u32) -> &(Similarity, f32) {
        &self.world[i as usize]
    }

    /// The world transform of the node's parent (identity for a root): the
    /// frame a world-space drag must be converted into.
    pub fn parent_world(&self, h: NodeHandle) -> Result<Similarity, NodeError> {
        match self.parent(h)? {
            Some(p) => Ok(self.world(p)?.0),
            None => Ok(Similarity::IDENTITY),
        }
    }

    /// Bring the depth-first order up to date (resolve_frame does this; a
    /// caller asking for positions between frames may too).
    pub fn ensure_order(&mut self) {
        if !self.order_stale {
            return;
        }
        let mut order = Vec::with_capacity(self.live as usize);
        let mut stack: Vec<u32> = Vec::with_capacity(64);
        for &r in &self.roots {
            stack.push(r);
            while let Some(n) = stack.pop() {
                let i = n as usize;
                self.pos[i] = order.len() as u32;
                self.size[i] = 1;
                order.push(n);
                let mut c = self.last_child[i];
                while c != NONE {
                    stack.push(c);
                    c = self.prev_sibling[c as usize];
                }
            }
        }
        for &n in order.iter().rev() {
            let p = self.parent[n as usize];
            if p != NONE {
                self.size[p as usize] += self.size[n as usize];
            }
        }
        debug_assert_eq!(
            order.len() as u32,
            self.live,
            "every live node is under a root"
        );
        self.order = order;
        self.order_stale = false;
    }

    /// Depth-first position → node index.
    pub fn order(&mut self) -> &[u32] {
        self.ensure_order();
        &self.order
    }

    /// The node's subtree as a depth-first `(start, len)` range.
    pub fn subtree_range(&mut self, h: NodeHandle) -> Result<(u32, u32), NodeError> {
        let i = self.check(h)?;
        self.ensure_order();
        Ok((self.pos[i], self.size[i]))
    }

    pub fn local_rows(&self) -> &[Similarity] {
        &self.local
    }
    pub fn post_rows(&self) -> &[PostScale] {
        &self.post
    }
    pub fn appearance_rows(&self) -> &[Appearance] {
        &self.appearance
    }
    pub fn order_rows(&self) -> &[u32] {
        &self.order
    }
    /// Slot → depth-first position, and slot → subtree size (the node and
    /// its descendants): a subtree is `order_rows()[pos .. pos + size]`.
    /// Current only after [`Self::ensure_order`] (every resolve runs it);
    /// a top-down walk that skips a subtree jumps `size` positions.
    pub fn positions(&self) -> &[u32] {
        &self.pos
    }
    pub fn subtree_sizes(&self) -> &[u32] {
        &self.size
    }
    /// Whether the depth-first order is current (no structural edit since
    /// the last [`Self::ensure_order`]).
    pub fn order_is_current(&self) -> bool {
        !self.order_stale
    }
    /// Slot `i`'s parent slot ([`NONE`] for a root).
    pub fn parent_slot(&self, i: u32) -> u32 {
        self.parent[i as usize]
    }
    /// Slot `i`'s children, in insertion order (from the sibling links;
    /// valid whatever the state of the order).
    pub fn child_slots(&self, i: u32) -> impl Iterator<Item = u32> + '_ {
        let mut c = self.first_child[i as usize];
        std::iter::from_fn(move || {
            if c == NONE {
                return None;
            }
            let out = c;
            c = self.next_sibling[c as usize];
            Some(out)
        })
    }

    /// Resolve the frame: every marked node's subtree, merged into ranges,
    /// into the world table; then clear the marks. See the module header.
    pub fn resolve_frame(&mut self) -> FramePlan {
        self.ensure_order();
        let ranges = self.dirty_ranges();
        for &(s, n) in &ranges {
            self.resolve_range(s, n, true);
        }
        self.dirty.clear();
        let resolved = ranges.iter().map(|r| r.1).sum();
        FramePlan { ranges, resolved }
    }

    /// The union of every dirty node's subtree, merged, ascending. Few dirty
    /// nodes sort; many sweep the order once (an O(n) pass beats sorting
    /// tens of thousands of ranges).
    fn dirty_ranges(&self) -> Vec<(u32, u32)> {
        let n = self.order.len();
        let dirty = self.dirty.len();
        if dirty == 0 || n == 0 {
            return Vec::new();
        }
        if dirty <= 4096 {
            let spans: Vec<(u32, u32)> = self
                .dirty
                .iter()
                .filter(|&i| self.alive[i as usize])
                .map(|i| {
                    (
                        self.pos[i as usize],
                        self.pos[i as usize] + self.size[i as usize],
                    )
                })
                .collect();
            return merge(spans);
        }
        let mut out: Vec<(u32, u32)> = Vec::new();
        let mut end_at = vec![0u32; n];
        for i in self.dirty.iter().filter(|&i| self.alive[i as usize]) {
            let (s, e) = (
                self.pos[i as usize] as usize,
                self.pos[i as usize] + self.size[i as usize],
            );
            end_at[s] = end_at[s].max(e);
        }
        let mut cur: Option<(u32, u32)> = None;
        for (p, &e) in end_at.iter().enumerate() {
            let p = p as u32;
            match &mut cur {
                Some(c) if p <= c.1 => c.1 = c.1.max(e),
                _ => {
                    if let Some(c) = cur.take() {
                        out.push(c);
                    }
                    if e > p {
                        cur = Some((p, e));
                    }
                }
            }
        }
        out.extend(cur);
        out.into_iter().map(|(s, e)| (s, e - s)).collect()
    }

    /// Test and debug aid: every structural invariant the resolve relies on.
    /// Panics with the first one that fails.
    pub fn assert_invariants(&mut self) {
        self.ensure_order();
        assert_eq!(
            self.order.len() as u32,
            self.live,
            "order length is the live count"
        );
        for (p, &n) in self.order.iter().enumerate() {
            let i = n as usize;
            assert!(self.alive[i], "order holds only live nodes ({n} at {p})");
            assert_eq!(self.pos[i] as usize, p, "pos inverts order for node {n}");
            // Pre-order: the first child follows its parent, each next sibling
            // follows the previous one's subtree, and the children's sizes add
            // up to the parent's.
            let mut expect = p as u32 + 1;
            let mut c = self.first_child[i];
            while c != NONE {
                assert!(self.alive[c as usize], "child {c} of {n} is live");
                assert_eq!(self.parent[c as usize], n, "child {c} names {n} as parent");
                assert_eq!(
                    self.pos[c as usize], expect,
                    "child {c} of {n} sits where pre-order puts it"
                );
                expect += self.size[c as usize];
                c = self.next_sibling[c as usize];
            }
            assert_eq!(expect, p as u32 + self.size[i], "subtree size of node {n}");
        }
    }
}

/// `[start, end)` spans, in any order, as sorted disjoint `(start, len)`
/// ranges with overlapping and adjacent spans merged.
fn merge(mut spans: Vec<(u32, u32)>) -> Vec<(u32, u32)> {
    spans.sort_unstable();
    let mut out: Vec<(u32, u32)> = Vec::with_capacity(spans.len());
    for (s, e) in spans {
        match out.last_mut() {
            Some(last) if s <= last.1 => last.1 = last.1.max(e),
            _ => out.push((s, e)),
        }
    }
    out.into_iter().map(|(s, e)| (s, e - s)).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn leaf(t: &mut NodeTables, parent: Option<NodeHandle>) -> NodeHandle {
        t.insert(parent, Similarity::IDENTITY, Appearance::IDENTITY)
            .unwrap()
    }

    #[test]
    fn a_stale_handle_is_refused_and_never_aliases_a_reused_slot() {
        let mut t = NodeTables::default();
        let root = leaf(&mut t, None);
        let a = leaf(&mut t, Some(root));
        assert_eq!(t.remove(a), Ok(1));
        // Refused straight away, by every accessor and every writer.
        assert_eq!(
            t.set_local(a, Similarity::from_translation([1.0; 3])),
            Err(NodeError::Stale(a))
        );
        assert_eq!(t.local(a), Err(NodeError::Stale(a)));
        assert_eq!(t.world(a).map(|_| ()), Err(NodeError::Stale(a)));
        assert_eq!(t.remove(a), Err(NodeError::Stale(a)));
        assert_eq!(
            t.insert(Some(a), Similarity::IDENTITY, Appearance::IDENTITY),
            Err(NodeError::Stale(a))
        );
        // The slot is reused under a new generation, and the old handle
        // still cannot reach it.
        let d = leaf(&mut t, Some(root));
        assert_eq!(d.index(), a.index(), "a freed slot is reused");
        assert_ne!(d.generation(), a.generation());
        t.set_local(d, Similarity::from_translation([5.0, 0.0, 0.0]))
            .unwrap();
        assert_eq!(
            t.local(a),
            Err(NodeError::Stale(a)),
            "the old handle must not read the new occupant"
        );
        assert_eq!(
            t.set_local(a, Similarity::IDENTITY),
            Err(NodeError::Stale(a))
        );
        assert_eq!(t.local(d).unwrap().translation, [5.0, 0.0, 0.0]);
        t.assert_invariants();
    }

    #[test]
    fn removing_a_node_frees_its_subtree() {
        let mut t = NodeTables::default();
        let root = leaf(&mut t, None);
        let dir = leaf(&mut t, Some(root));
        let sub = leaf(&mut t, Some(dir));
        let file = leaf(&mut t, Some(sub));
        let keep = leaf(&mut t, Some(root));
        assert_eq!(t.remove(dir), Ok(3));
        for h in [dir, sub, file] {
            assert!(!t.is_live(h));
        }
        assert!(t.is_live(keep));
        assert_eq!(t.live_count(), 2);
        assert_eq!(t.children(root).unwrap(), vec![keep]);
        t.assert_invariants();
    }

    /// A small tree: root → {a → {a1, a2 → {a2x}}, b → {b1}, c}.
    fn tree(t: &mut NodeTables) -> [NodeHandle; 9] {
        let root = leaf(t, None);
        let a = leaf(t, Some(root));
        let a1 = leaf(t, Some(a));
        let a2 = leaf(t, Some(a));
        let a2x = leaf(t, Some(a2));
        let b = leaf(t, Some(root));
        let b1 = leaf(t, Some(b));
        let c = leaf(t, Some(root));
        let lone = leaf(t, None);
        [root, a, a1, a2, a2x, b, b1, c, lone]
    }

    #[test]
    fn a_dirty_subtree_is_one_contiguous_range_and_reparenting_keeps_it_so() {
        let mut t = NodeTables::default();
        let [root, a, a1, a2, a2x, b, b1, c, lone] = tree(&mut t);
        t.assert_invariants();
        let names = |t: &mut NodeTables, hs: &[NodeHandle]| -> Vec<u32> {
            let order = t.order().to_vec();
            hs.iter()
                .map(|h| order.iter().position(|&n| n == h.index()).unwrap() as u32)
                .collect()
        };
        assert_eq!(
            names(&mut t, &[root, a, a1, a2, a2x, b, b1, c, lone]),
            [0, 1, 2, 3, 4, 5, 6, 7, 8]
        );
        assert_eq!(t.subtree_range(a).unwrap(), (1, 4));
        assert_eq!(t.resolve_frame().resolved, 9, "a new node resolves");

        // One dirty node: exactly its subtree.
        t.set_local(a2, Similarity::from_translation([1.0, 0.0, 0.0]))
            .unwrap();
        let plan = t.resolve_frame();
        assert_eq!(plan.ranges, vec![(3, 2)]);
        assert_eq!(
            plan.slots(&t).collect::<Vec<_>>(),
            [a2.index(), a2x.index()]
        );

        // An ancestor subsumes its descendants; disjoint siblings stay apart.
        t.set_local(a2x, Similarity::IDENTITY).unwrap();
        t.set_local(a, Similarity::IDENTITY).unwrap();
        t.set_appearance(c, Appearance::IDENTITY).unwrap();
        let plan = t.resolve_frame();
        assert_eq!(plan.ranges, vec![(1, 4), (7, 1)]);
        assert_eq!(plan.resolved, 5);
        assert!(t.resolve_frame().is_empty(), "nothing dirty, nothing to do");

        // Reparent a2 (with a2x) under b: the order stays pre-order, the
        // moved subtree's range follows it, and its world now follows b.
        t.set_local(b, Similarity::from_translation([0.0, 10.0, 0.0]))
            .unwrap();
        t.set_local(a2, Similarity::from_translation([1.0, 0.0, 0.0]))
            .unwrap();
        t.resolve_frame();
        t.reparent(a2, Some(b)).unwrap();
        t.assert_invariants();
        assert_eq!(
            names(&mut t, &[root, a, a1, b, b1, a2, a2x, c, lone]),
            [0, 1, 2, 3, 4, 5, 6, 7, 8]
        );
        assert_eq!(t.subtree_range(b).unwrap(), (3, 4));
        assert_eq!(t.subtree_range(a).unwrap(), (1, 2));
        let plan = t.resolve_frame();
        assert_eq!(
            plan.ranges,
            vec![(5, 2)],
            "only the moved subtree re-resolves"
        );
        assert_eq!(t.world(a2x).unwrap().0.translation, [1.0, 10.0, 0.0]);
        assert_eq!(
            t.resolved_world(a2x.index()).0.translation,
            [1.0, 10.0, 0.0],
            "the resolve wrote the moved world"
        );

        // To a root and back; a cycle is refused and changes nothing.
        t.reparent(a, None).unwrap();
        t.assert_invariants();
        assert_eq!(
            t.reparent(b, Some(b1)),
            Err(NodeError::Cycle {
                node: b,
                parent: b1
            })
        );
        assert_eq!(
            t.reparent(root, Some(a2x)),
            Err(NodeError::Cycle {
                node: root,
                parent: a2x
            })
        );
        t.reparent(a, Some(root)).unwrap();
        t.assert_invariants();
        assert_eq!(t.parent(a).unwrap(), Some(root));
        assert_eq!(t.children(root).unwrap(), vec![b, c, a]);
    }

    #[test]
    fn many_dirty_nodes_sweep_to_the_same_ranges_a_sort_gives() {
        // Past the sort threshold (4096 dirty nodes) the ranges come from the
        // O(n) sweep; both must agree with a brute-force cover.
        let mut t = NodeTables::default();
        let root = leaf(&mut t, None);
        let mut dirs = Vec::new();
        for _ in 0..200 {
            let d = leaf(&mut t, Some(root));
            for _ in 0..40 {
                leaf(&mut t, Some(d));
            }
            dirs.push(d);
        }
        t.resolve_frame();
        for (k, &d) in dirs.iter().enumerate() {
            if k % 3 != 1 {
                for (j, f) in t.children(d).unwrap().into_iter().enumerate() {
                    if j % 5 != 4 {
                        t.set_local(f, Similarity::IDENTITY).unwrap();
                    }
                }
            }
            if k % 7 == 0 {
                t.set_local(d, Similarity::IDENTITY).unwrap();
            }
        }
        // The brute-force cover: every dirty node's whole subtree.
        let mut cover = vec![false; t.live_count() as usize];
        for i in t.dirty.iter() {
            let (s, n) = (t.pos[i as usize], t.size[i as usize]);
            for p in s..s + n {
                cover[p as usize] = true;
            }
        }
        assert!(t.dirty.len() > 4096, "the test must reach the sweep");
        let ranges = t.dirty_ranges();
        let mut got = vec![false; cover.len()];
        for (s, n) in &ranges {
            for p in *s..s + n {
                got[p as usize] = true;
            }
        }
        assert_eq!(got, cover);
        for w in ranges.windows(2) {
            assert!(
                w[0].0 + w[0].1 < w[1].0,
                "merged ranges are disjoint and non-adjacent: {w:?}"
            );
        }
    }

    #[test]
    fn world_composes_the_whole_chain_top_down_with_alpha_multiplied() {
        let mut t = NodeTables::default();
        let root = t
            .insert(
                None,
                Similarity {
                    scale: 2.0,
                    ..Similarity::from_translation([10.0, 0.0, 0.0])
                },
                Appearance::IDENTITY,
            )
            .unwrap();
        let dir = t
            .insert(
                Some(root),
                Similarity::from_translation([0.0, 5.0, 0.0]),
                Appearance {
                    tint: [1.0, 1.0, 1.0, 0.5],
                    ..Appearance::IDENTITY
                },
            )
            .unwrap();
        let file = t
            .insert(
                Some(dir),
                Similarity::from_translation([1.0, 1.0, 1.0]),
                Appearance {
                    tint: [0.2, 0.4, 0.6, 0.5],
                    ..Appearance::IDENTITY
                },
            )
            .unwrap();
        let (w, alpha) = t.world(file).unwrap();
        // Root first: (root ∘ dir) ∘ file, the order bevy sums in.
        let expect = Similarity::compose(
            &Similarity::compose(&t.local(root).unwrap(), &t.local(dir).unwrap()),
            &t.local(file).unwrap(),
        );
        assert_eq!(w, expect);
        assert_eq!(w.translation, [12.0, 12.0, 2.0]);
        assert_eq!(alpha, 0.25);
        assert_eq!(t.parent_world(file).unwrap(), t.world(dir).unwrap().0);
    }

    /// A translation chain sums root first, which is not the leaf-first sum:
    /// with these values the two orders differ in the last bit, and the
    /// resolve must give bevy's (left-to-right) answer.
    #[test]
    fn a_translation_chain_sums_root_first() {
        let mut t = NodeTables::default();
        let a = t
            .insert(
                None,
                Similarity::from_translation([1.1, 0.0, 0.0]),
                Appearance::IDENTITY,
            )
            .unwrap();
        let b = t
            .insert(
                Some(a),
                Similarity::from_translation([2.2, 0.0, 0.0]),
                Appearance::IDENTITY,
            )
            .unwrap();
        let c = t
            .insert(
                Some(b),
                Similarity::from_translation([3.3, 0.0, 0.0]),
                Appearance::IDENTITY,
            )
            .unwrap();
        let (w, _) = t.world(c).unwrap();
        assert_eq!(w.translation[0].to_bits(), ((1.1f32 + 2.2) + 3.3).to_bits());
        assert_ne!(
            ((1.1f32 + 2.2) + 3.3).to_bits(),
            (1.1f32 + (2.2 + 3.3)).to_bits(),
            "the example must tell the orders apart"
        );
    }

    /// `resolve_subtrees` visits every node under the given roots once,
    /// nested roots included, with exactly the bits `world` composes.
    #[test]
    fn resolving_subtrees_on_the_cpu_matches_world_node_for_node() {
        let mut t = NodeTables::default();
        let nodes = tree(&mut t);
        for (k, &h) in nodes.iter().enumerate() {
            let l = Similarity {
                translation: [k as f32 * 0.37, -(k as f32) * 1.1, 0.25],
                scale: 1.0 + k as f32 * 0.125,
                rotation: [0.0, 0.0, 0.130_526_2, 0.991_444_9],
            };
            t.set_local(h, l).unwrap();
            t.set_appearance(
                h,
                Appearance {
                    tint: [1.0, 1.0, 1.0, 0.5 + k as f32 * 0.05],
                    ..Appearance::IDENTITY
                },
            )
            .unwrap();
        }
        t.set_group_row(nodes[4], Some(9)).unwrap();
        // nodes[1] and one of its descendants, plus a disjoint subtree.
        let mut seen = Vec::new();
        t.resolve_subtrees(&[nodes[4], nodes[1], nodes[5]], |slot, row, w, a| {
            seen.push((slot, row, *w, a))
        });
        let mut slots: Vec<u32> = seen.iter().map(|s| s.0).collect();
        slots.sort_unstable();
        slots.dedup();
        assert_eq!(slots.len(), seen.len(), "each node once");
        let under = |t: &mut NodeTables, h: NodeHandle| {
            let (s, n) = t.subtree_range(h).unwrap();
            t.order()[s as usize..(s + n) as usize].to_vec()
        };
        let mut want: Vec<u32> = [nodes[1], nodes[5]]
            .iter()
            .flat_map(|&h| under(&mut t, h))
            .collect();
        want.sort_unstable();
        want.dedup();
        assert_eq!(slots, want);
        for (slot, row, w, a) in seen {
            let h = *nodes.iter().find(|h| h.index() == slot).unwrap();
            assert_eq!((w, a), t.world(h).unwrap(), "slot {slot}");
            assert_eq!(row, t.group_row(h).unwrap());
        }
    }
}
