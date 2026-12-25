//! String interning, adoption, and garbage collection for grapheme clusters and `OSC 8`
//! hyperlinks mirrored into [`Screen`].

use std::collections::hash_map::RandomState;
use std::collections::HashMap;
use std::hash::BuildHasher;
use term_cells::{union_col_span, LinkSpan, Screen, CLUSTER_BASE};
use termd_client::cells::{CellsFrame, WireHyperlinks};

/// Most multi-codepoint clusters interned into [`Screen::clusters`] (`glyph-vt`'s limit); past
/// it a cluster falls back to its first scalar, as `glyph-vt` does.
pub(super) const CLUSTER_LIMIT: usize = 65_536;
/// Interned clusters below this count are never compacted.
pub(super) const CLUSTER_COMPACT_MIN: usize = 4096;

/// Hash-bucket index over an external `Vec<String>` that eliminates double `String` allocations
/// when interning grapheme clusters or hyperlink URIs.
#[derive(Default)]
pub(super) struct StrIndex {
    hasher: RandomState,
    primary: HashMap<u64, u32>,
    collisions: Vec<(u64, u32)>,
}

impl StrIndex {
    #[inline]
    pub(super) fn hash_str(&self, s: &str) -> u64 {
        self.hasher.hash_one(s)
    }

    #[inline]
    pub(super) fn get_with_hash(&self, table: &[String], hash: u64, s: &str) -> Option<u32> {
        let &first = self.primary.get(&hash)?;
        if table.get(first as usize).is_some_and(|t| t == s) {
            return Some(first);
        }
        for &(h, idx) in &self.collisions {
            if h == hash && table.get(idx as usize).is_some_and(|t| t == s) {
                return Some(idx);
            }
        }
        None
    }

    #[inline]
    pub(super) fn insert_hash(&mut self, hash: u64, idx: u32) {
        if let std::collections::hash_map::Entry::Vacant(v) = self.primary.entry(hash) {
            v.insert(idx);
        } else {
            self.collisions.push((hash, idx));
        }
    }

    #[inline]
    pub(super) fn len(&self) -> usize {
        self.primary.len() + self.collisions.len()
    }

    pub(super) fn clear(&mut self) {
        self.primary.clear();
        self.collisions.clear();
    }

    pub(super) fn rebuild(&mut self, table: &[String]) {
        self.clear();
        for (i, text) in table.iter().enumerate() {
            let h = self.hash_str(text);
            if self.get_with_hash(table, h, text).is_none() {
                self.insert_hash(h, i as u32);
            }
        }
    }
}

/// Side index and compaction tracker for multi-codepoint grapheme clusters in [`Screen::clusters`].
#[derive(Default)]
pub(super) struct ClusterTable {
    /// Hash-bucket index over [`Screen::clusters`] (no duplicated `String` keys).
    ids: StrIndex,
    /// `screen.clusters.len()` as this consumer last left it; any other length means someone else
    /// (`glyph-vt`, a disconnect clear) rewrote the list and the interning map is stale.
    last_len: usize,
    /// True once any cluster-bearing cell has been overwritten or scrolled off since the last
    /// compaction scan, so dead clusters can be reclaimed even without new clusters arriving.
    dropped: bool,
}

impl ClusterTable {
    pub(super) fn clear(&mut self) {
        self.ids.clear();
        self.last_len = 0;
        self.dropped = false;
    }

    pub(super) fn mark_dropped(&mut self) {
        self.dropped = true;
    }

    pub(super) fn record_len(&mut self, screen: &Screen) {
        self.last_len = screen.clusters.len();
    }

    /// Rebuilds the cluster index from `screen.clusters` when someone else (`glyph-vt` before a
    /// raw -> cells switch, a disconnect clear) rewrote the list, so new clusters append to it
    /// and existing indices stay valid.
    pub(super) fn adopt(&mut self, screen: &Screen) {
        if screen.clusters.len() == self.last_len && self.ids.len() <= self.last_len {
            return;
        }
        self.ids.rebuild(&screen.clusters);
        self.last_len = screen.clusters.len();
    }

    /// `glyph-vt` cluster rule: one scalar stays a scalar, more are interned (stable index,
    /// single `String` allocation via `StrIndex`), past the limit the first scalar stands in.
    pub(super) fn intern(&mut self, text: &str, limit: usize, screen: &mut Screen) -> u32 {
        let mut chars = text.chars();
        let first = chars.next().map_or(0, u32::from);
        if chars.next().is_none() {
            return first;
        }
        let hash = self.ids.hash_str(text);
        if let Some(idx) = self.ids.get_with_hash(&screen.clusters, hash, text) {
            return CLUSTER_BASE + idx;
        }
        if screen.clusters.len() >= limit {
            return first;
        }
        let idx = screen.clusters.len() as u32;
        screen.clusters.push(text.to_owned());
        self.ids.insert_hash(hash, idx);
        CLUSTER_BASE + idx
    }

    /// Compacts `screen.clusters` once it is large and mostly unreferenced, remapping the screen
    /// and stamping every remapped row.
    pub(super) fn maybe_compact(
        &mut self,
        dims: (u16, u16),
        limit: usize,
        compact_min: usize,
        screen: &mut Screen,
        rewritten: Option<&mut [(u16, u16)]>,
    ) {
        let n = screen.clusters.len();
        if n <= compact_min || (n == self.last_len && !self.dropped && n < limit) {
            return;
        }
        self.compact(dims, screen, rewritten, false);
    }

    pub(super) fn compact(
        &mut self,
        dims: (u16, u16),
        screen: &mut Screen,
        mut rewritten: Option<&mut [(u16, u16)]>,
        force: bool,
    ) {
        let (cols, rows) = dims;
        let n = screen.clusters.len();
        self.dropped = false;
        if n == 0 {
            return;
        }
        let mut remap = vec![u32::MAX; n];
        let mut live = 0usize;
        for cell in &screen.cells {
            if cell.content >= CLUSTER_BASE {
                let i = (cell.content - CLUSTER_BASE) as usize;
                if i < n && remap[i] == u32::MAX {
                    remap[i] = 0;
                    live += 1;
                }
            }
        }
        if live == n || (!force && n <= 2 * live) {
            return;
        }
        let mut next = Vec::with_capacity(live);
        for (i, slot) in remap.iter_mut().enumerate() {
            if *slot == 0 {
                *slot = CLUSTER_BASE + next.len() as u32;
                next.push(std::mem::take(&mut screen.clusters[i]));
            }
        }
        screen.clusters = next;
        self.ids.rebuild(&screen.clusters);
        self.last_len = screen.clusters.len();
        let cols = usize::from(cols);
        for r in 0..rows {
            let base = usize::from(r) * cols;
            let row = &mut screen.cells[base..base + cols];
            let mut min_x: Option<usize> = None;
            let mut max_x: usize = 0;
            for (x, cell) in row.iter_mut().enumerate() {
                if cell.content >= CLUSTER_BASE {
                    let idx = (cell.content - CLUSTER_BASE) as usize;
                    if idx < n {
                        let mapped = remap[idx];
                        if cell.content != mapped {
                            cell.content = mapped;
                            if min_x.is_none() {
                                min_x = Some(x);
                            }
                            max_x = x;
                        }
                    }
                }
            }
            if let Some(lo) = min_x {
                let mut hi = max_x + 1;
                if hi < cols && screen.cells[base + max_x].width == 2 {
                    hi += 1;
                }
                screen.touch_row(r);
                if let Some(rw) = rewritten.as_deref_mut() {
                    let slot = &mut rw[usize::from(r)];
                    *slot = union_col_span(*slot, (lo as u16, hi as u16));
                }
            }
        }
    }
}

/// Side index and garbage collector for `OSC 8` hyperlink URIs in [`Screen::hyperlinks`].
#[derive(Default)]
pub(super) struct HyperlinkTable {
    /// Hash-bucket index over [`Screen::hyperlinks`] (no duplicated `String` keys).
    ids: StrIndex,
    /// `screen.hyperlinks.len()` as this consumer last left it.
    last_len: usize,
}

impl HyperlinkTable {
    pub(super) fn clear(&mut self) {
        self.ids.clear();
        self.last_len = 0;
    }

    pub(super) fn record_len(&mut self, screen: &Screen) {
        self.last_len = screen.hyperlinks.len();
    }

    pub(super) fn adopt(&mut self, screen: &Screen) {
        if screen.hyperlinks.len() == self.last_len && self.ids.len() <= self.last_len {
            return;
        }
        self.rebuild(screen);
    }

    pub(super) fn rebuild(&mut self, screen: &Screen) {
        self.ids.rebuild(&screen.hyperlinks);
        self.last_len = screen.hyperlinks.len();
    }

    /// Interns an `OSC 8` hyperlink URI into `screen.hyperlinks` without a duplicate `String`
    /// allocation in the side index.
    pub(super) fn intern(&mut self, uri: &str, screen: &mut Screen) -> u32 {
        let hash = self.ids.hash_str(uri);
        if let Some(idx) = self.ids.get_with_hash(&screen.hyperlinks, hash, uri) {
            return idx;
        }
        let idx = screen.hyperlinks.len() as u32;
        screen.hyperlinks.push(uri.to_owned());
        self.ids.insert_hash(hash, idx);
        idx
    }

    /// Replaces `screen.hyperlinks` and `screen.link_spans` from a `FULL` frame in first-reference
    /// order, bumping `screen.generation` only when the hyperlink table or spans changed.
    pub(super) fn apply_full(&mut self, links: Option<&WireHyperlinks>, screen: &mut Screen) {
        let mut uris: Vec<String> = Vec::new();
        let mut spans = Vec::new();
        if let Some(links) = links {
            let mut remap = vec![u32::MAX; links.uris.len()];
            for sp in &links.spans {
                let slot = &mut remap[usize::from(sp.uri_idx)];
                if *slot == u32::MAX {
                    *slot = uris.len() as u32;
                    uris.push(links.uris[usize::from(sp.uri_idx)].clone());
                }
                spans.push(LinkSpan {
                    row: sp.row,
                    start_col: sp.start_col,
                    end_col: sp.end_col,
                    link_id: *slot,
                });
            }
        }
        if screen.hyperlinks != uris || screen.link_spans != spans {
            screen.hyperlinks = uris;
            screen.link_spans = spans;
            screen.generation += 1;
            self.rebuild(screen);
        } else {
            self.adopt(screen);
        }
    }

    /// Updates `screen.link_spans` and `screen.hyperlinks` for a delta frame, pruning dirty rows,
    /// interning new spans, and collecting unreferenced URIs once the table grows sparse.
    pub(super) fn apply_delta(&mut self, frame: &CellsFrame, screen: &mut Screen) {
        let mut links_changed = false;
        if !frame.rows.is_empty() && !screen.link_spans.is_empty() {
            let before = screen.link_spans.len();
            screen.link_spans.retain(|sp| {
                frame
                    .rows
                    .binary_search_by_key(&sp.row, |r| r.row_y)
                    .is_err()
            });
            links_changed |= screen.link_spans.len() != before;
        }
        if let Some(links) = &frame.hyperlinks {
            let mut remap = vec![u32::MAX; links.uris.len()];
            for sp in &links.spans {
                let slot = &mut remap[usize::from(sp.uri_idx)];
                if *slot == u32::MAX {
                    let uri = &links.uris[usize::from(sp.uri_idx)];
                    *slot = self.intern(uri, screen);
                }
                screen.link_spans.push(LinkSpan {
                    row: sp.row,
                    start_col: sp.start_col,
                    end_col: sp.end_col,
                    link_id: *slot,
                });
                links_changed = true;
            }
            screen.link_spans.sort_by_key(|sp| (sp.row, sp.start_col));
        }
        if screen.hyperlinks.len() > 2 * screen.link_spans.len().max(16) {
            gc_hyperlinks(screen);
            self.rebuild(screen);
            links_changed = true;
        }
        if links_changed {
            screen.generation += 1;
        }
    }
}

/// Keeps only the URIs some span references, in first-reference order.
fn gc_hyperlinks(screen: &mut Screen) {
    let mut remap = vec![u32::MAX; screen.hyperlinks.len()];
    let mut kept = Vec::new();
    for sp in &mut screen.link_spans {
        let i = sp.link_id as usize;
        if remap[i] == u32::MAX {
            remap[i] = kept.len() as u32;
            kept.push(std::mem::take(&mut screen.hyperlinks[i]));
        }
        sp.link_id = remap[i];
    }
    screen.hyperlinks = kept;
}
