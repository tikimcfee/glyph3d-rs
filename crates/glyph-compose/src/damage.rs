//! General-purpose scene and sub-element damage tracker for Stage frames.
//!
//! Diffs window slabs (rect + content version) and HUD layers (rect + per-element `UiRect` /
//! `UiText` hashes) against the previously presented frame, producing minimal coalesced
//! screen-space [`DamageRect`]s without per-view dirty-rect boilerplate.
//!
//! - Identical frames return `None` (callers may skip GPU render and present).
//! - Changing a single button or text label emits only that element's bounding box.
//! - Distant changes (e.g., top bar + bottom dock) stay separate disjoint rects instead of
//!   inflating into a full-screen damage box.

use std::collections::HashMap;

use glyph_ui::{UiDrawList, UiRect, UiText};
use glyph_wm::Rect2D;

/// Default maximum disjoint damage rects before collapsing to a full-screen damage signal.
pub const DEFAULT_MAX_DAMAGE_RECTS: usize = 16;

/// Minimal deterministic 64-bit FNV-1a hasher for scene damage diffing.
#[derive(Clone, Copy)]
struct Fnv64(u64);

impl Fnv64 {
    const OFFSET: u64 = 0xcbf2_9ce4_8422_2325;
    const PRIME: u64 = 0x0000_0100_0000_01b3;

    #[inline]
    fn new() -> Self {
        Self(Self::OFFSET)
    }

    #[inline]
    fn write_bytes(&mut self, bytes: &[u8]) {
        for &b in bytes {
            self.0 ^= u64::from(b);
            self.0 = self.0.wrapping_mul(Self::PRIME);
        }
    }

    #[inline]
    fn write_u32(&mut self, v: u32) {
        self.write_bytes(&v.to_le_bytes());
    }

    #[inline]
    fn write_u64(&mut self, v: u64) {
        self.write_bytes(&v.to_le_bytes());
    }

    #[inline]
    fn write_f32(&mut self, v: f32) {
        // Normalize -0.0 to +0.0 so identical visual coordinates hash identically.
        let bits = if v == 0.0 { 0u32 } else { v.to_bits() };
        self.write_u32(bits);
    }

    #[inline]
    fn write_str(&mut self, s: &str) {
        self.write_u64(s.len() as u64);
        self.write_bytes(s.as_bytes());
    }

    #[inline]
    fn finish(self) -> u64 {
        self.0
    }
}

/// Screen-space pixel damage rectangle (`x, y, w, h >= 0`).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct DamageRect {
    pub x: i32,
    pub y: i32,
    pub w: i32,
    pub h: i32,
}

fn hash_rect2d(h: &mut Fnv64, r: Rect2D) {
    h.write_f32(r.x);
    h.write_f32(r.y);
    h.write_f32(r.width);
    h.write_f32(r.height);
}

fn hash_ui_rect(r: &UiRect) -> u64 {
    let mut h = Fnv64::new();
    h.write_u32(1);
    for v in r.rect {
        h.write_f32(v);
    }
    for v in r.fill {
        h.write_f32(v);
    }
    for v in r.border {
        h.write_f32(v);
    }
    h.write_f32(r.border_width);
    h.write_f32(r.radius);
    h.write_u32(r.corners);
    h.write_f32(r.z);
    h.finish()
}

fn hash_ui_text(t: &UiText) -> u64 {
    let mut h = Fnv64::new();
    h.write_u32(2);
    h.write_f32(t.pos[0]);
    h.write_f32(t.pos[1]);
    h.write_str(&t.text);
    for v in t.color {
        h.write_f32(v);
    }
    h.write_f32(t.font_px);
    h.write_f32(t.max_width.unwrap_or(-1.0));
    h.write_f32(t.z);
    if let Some(style) = t.style {
        h.write_u32(1);
        h.write_u32(match style.role {
            glyph_ui::FontRole::Monospace => 0,
            glyph_ui::FontRole::ProportionalSans => 1,
        });
        h.write_u32(u32::from(style.weight.as_u16()));
        h.write_u32(u32::from(style.italic));
        h.write_f32(style.font_size_px);
    } else {
        h.write_u32(0);
    }
    h.write_u32(u32::from(t.ellipsize));
    h.finish()
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct ElementSig {
    hash: u64,
    bounds: DamageRect,
}

#[derive(Clone, Debug)]
struct LayerSnapshot {
    bounds: DamageRect,
    rect_hash: u64,
    whole_hash: u64,
    elements: Vec<ElementSig>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct WindowSnapshot {
    bounds: DamageRect,
    rect_hash: u64,
    version: u64,
}

/// Snapshot of one Stage window slab for automatic damage diffing.
#[derive(Clone, Copy, Debug)]
pub struct WindowDamageInput {
    pub id: u64,
    pub rect: Rect2D,
    pub content_version: u64,
}

/// Snapshot of one Stage HUD layer for automatic damage diffing.
pub struct LayerDamageInput<'a> {
    pub id: u64,
    pub rect: Rect2D,
    pub draw_list: &'a UiDrawList,
}

/// Tracks committed Stage window slabs and HUD layers to emit minimal screen-space damage.
#[derive(Clone, Debug)]
pub struct DamageTracker {
    screen_w: i32,
    screen_h: i32,
    font_aspect: f32,
    max_rects: usize,
    align_px: i32,
    prev_windows: HashMap<u64, WindowSnapshot>,
    prev_layers: HashMap<u64, LayerSnapshot>,
    force_full: bool,
}

impl DamageTracker {
    /// Creates a new tracker for a `(screen_w, screen_h)` surface (first frame emits full damage).
    #[must_use]
    pub fn new(screen_w: u32, screen_h: u32, font_aspect: f32) -> Self {
        let max_dim = (i32::MAX - 64) as u32;
        let aspect = if font_aspect.is_finite() {
            font_aspect.clamp(0.35, 0.9)
        } else {
            0.55
        };
        Self {
            screen_w: screen_w.min(max_dim) as i32,
            screen_h: screen_h.min(max_dim) as i32,
            font_aspect: aspect,
            max_rects: DEFAULT_MAX_DAMAGE_RECTS,
            align_px: 4,
            prev_windows: HashMap::new(),
            prev_layers: HashMap::new(),
            force_full: true,
        }
    }

    /// Sets the maximum number of disjoint rects returned before collapsing to full-screen (`[]`).
    #[must_use]
    pub fn with_max_rects(mut self, max_rects: usize) -> Self {
        self.max_rects = max_rects.max(1);
        self
    }

    /// Sets outward pixel alignment (power of two, `1..=64`) for emitted rects.
    #[must_use]
    pub fn with_align_px(mut self, align_px: u32) -> Self {
        let a = if align_px <= 1 {
            1
        } else {
            align_px.min(64).next_power_of_two() as i32
        };
        self.align_px = a;
        self
    }

    /// Forces the next frame to report full-screen damage (e.g. after wake or reconnect).
    pub fn invalidate_all(&mut self) {
        self.force_full = true;
    }

    /// Whether the next commit must perform a full-screen diff (cannot use a partial-layer fast path).
    #[must_use]
    pub fn is_force_full(&self) -> bool {
        self.force_full
    }

    /// Returns the committed content hash for HUD layer `id`, avoiding a second walk of its draw list.
    #[must_use]
    pub fn layer_hash(&self, id: u64) -> Option<u64> {
        self.prev_layers.get(&id).map(|l| l.whole_hash)
    }

    /// Diffs `windows` + `layers` against the previously committed scene and advances state.
    ///
    /// Returns:
    /// - `None` when the scene is completely unchanged (caller may skip GPU render and present).
    /// - `Some(vec)` with minimal coalesced screen-space [`DamageRect`]s (`vec.is_empty()` means
    ///   full-screen refresh).
    pub fn diff_and_commit(
        &mut self,
        windows: &[WindowDamageInput],
        layers: &[LayerDamageInput<'_>],
    ) -> Option<Vec<DamageRect>> {
        self.diff_and_commit_partial(windows, layers, false)
    }

    /// Diffs `windows` and `updated_layers` against the previously committed scene.
    ///
    /// When `retain_other_layers` is `true` (and `force_full` is `false`), previously committed
    /// HUD layers not present in `updated_layers` are retained as-is without re-hashing their
    /// `UiRect`/`UiText` elements, making pure-scroll frames O(1) in chrome size.
    pub fn diff_and_commit_partial(
        &mut self,
        windows: &[WindowDamageInput],
        updated_layers: &[LayerDamageInput<'_>],
        retain_other_layers: bool,
    ) -> Option<Vec<DamageRect>> {
        let mut next_windows = HashMap::with_capacity(windows.len());
        for w in windows {
            let mut rh = Fnv64::new();
            hash_rect2d(&mut rh, w.rect);
            next_windows.insert(
                w.id,
                WindowSnapshot {
                    bounds: self.clamp_rect(w.rect.x, w.rect.y, w.rect.width, w.rect.height),
                    rect_hash: rh.finish(),
                    version: w.content_version,
                },
            );
        }

        if self.force_full {
            let mut next_layers = HashMap::with_capacity(updated_layers.len());
            for l in updated_layers {
                next_layers.insert(l.id, self.snapshot_layer(l.rect, l.draw_list));
            }
            self.force_full = false;
            self.prev_windows = next_windows;
            self.prev_layers = next_layers;
            return Some(Vec::new()); // empty = full screen
        }

        let mut raw_damage: Vec<DamageRect> = Vec::new();

        // 1. Diff window slabs
        for (&id, &nw) in &next_windows {
            match self.prev_windows.get(&id) {
                None => push_non_empty(&mut raw_damage, nw.bounds),
                Some(&ow) if ow != nw => {
                    push_non_empty(&mut raw_damage, ow.bounds);
                    if ow.bounds != nw.bounds {
                        push_non_empty(&mut raw_damage, nw.bounds);
                    }
                }
                Some(_) => {}
            }
        }
        for (&id, &ow) in &self.prev_windows {
            if !next_windows.contains_key(&id) {
                push_non_empty(&mut raw_damage, ow.bounds);
            }
        }

        // 2. Diff HUD layers (with per-element sub-diffing when layer rect stayed exact)
        if retain_other_layers {
            for l in updated_layers {
                let nl = self.snapshot_layer(l.rect, l.draw_list);
                match self.prev_layers.get(&l.id) {
                    None => push_non_empty(&mut raw_damage, nl.bounds),
                    Some(ol) if ol.bounds != nl.bounds || ol.rect_hash != nl.rect_hash => {
                        push_non_empty(&mut raw_damage, ol.bounds);
                        if ol.bounds != nl.bounds {
                            push_non_empty(&mut raw_damage, nl.bounds);
                        }
                    }
                    Some(ol) if ol.whole_hash != nl.whole_hash => {
                        let before = raw_damage.len();
                        diff_elements(&ol.elements, &nl.elements, &mut raw_damage);
                        if raw_damage.len() == before {
                            push_non_empty(&mut raw_damage, nl.bounds);
                        }
                    }
                    Some(_) => {}
                }
                self.prev_layers.insert(l.id, nl);
            }
        } else {
            let mut next_layers = HashMap::with_capacity(updated_layers.len());
            for l in updated_layers {
                next_layers.insert(l.id, self.snapshot_layer(l.rect, l.draw_list));
            }
            for (&id, nl) in &next_layers {
                match self.prev_layers.get(&id) {
                    None => push_non_empty(&mut raw_damage, nl.bounds),
                    Some(ol) if ol.bounds != nl.bounds || ol.rect_hash != nl.rect_hash => {
                        push_non_empty(&mut raw_damage, ol.bounds);
                        if ol.bounds != nl.bounds {
                            push_non_empty(&mut raw_damage, nl.bounds);
                        }
                    }
                    Some(ol) if ol.whole_hash != nl.whole_hash => {
                        let before = raw_damage.len();
                        diff_elements(&ol.elements, &nl.elements, &mut raw_damage);
                        if raw_damage.len() == before {
                            push_non_empty(&mut raw_damage, nl.bounds);
                        }
                    }
                    Some(_) => {}
                }
            }
            for (&id, ol) in &self.prev_layers {
                if !next_layers.contains_key(&id) {
                    push_non_empty(&mut raw_damage, ol.bounds);
                }
            }
            self.prev_layers = next_layers;
        }

        self.prev_windows = next_windows;

        if raw_damage.is_empty() {
            return None;
        }

        let coalesced = coalesce_rects(raw_damage, self.screen_w, self.screen_h);
        // If total damaged area exceeds 80% of screen or exceeds max_rects, send full screen.
        let screen_area = i64::from(self.screen_w) * i64::from(self.screen_h);
        let damaged_area: i64 = coalesced
            .iter()
            .map(|r| i64::from(r.w) * i64::from(r.h))
            .sum();
        if coalesced.len() > self.max_rects || damaged_area * 10 >= screen_area * 8 {
            Some(Vec::new())
        } else {
            Some(coalesced)
        }
    }

    fn snapshot_layer(&self, rect: Rect2D, dl: &UiDrawList) -> LayerSnapshot {
        let bounds = self.clamp_rect(rect.x, rect.y, rect.width, rect.height);
        let mut rect_h = Fnv64::new();
        hash_rect2d(&mut rect_h, rect);
        let rect_hash = rect_h.finish();
        let mut whole = Fnv64::new();
        whole.write_u64(rect_hash);
        let mut elements = Vec::with_capacity(dl.rects.len() + dl.texts.len());

        for r in &dl.rects {
            let h = hash_ui_rect(r);
            whole.write_u64(h);
            let pad = r.border_width.max(0.0) + 2.0;
            let eb = self.clamp_to(
                rect.x + r.rect[0] - pad,
                rect.y + r.rect[1] - pad,
                r.rect[2] + pad * 2.0,
                r.rect[3] + pad * 2.0,
                bounds,
            );
            elements.push(ElementSig {
                hash: h,
                bounds: eb,
            });
        }

        for t in &dl.texts {
            let h = hash_ui_text(t);
            whole.write_u64(h);
            let adv = t.font_px * self.font_aspect;
            let est_w = (glyph_font::text_display_cols(&t.text) as f32) * adv + 6.0;
            let w = match t.max_width {
                Some(mw) => est_w.min(mw + 4.0),
                None => est_w,
            };
            let eb = self.clamp_to(
                rect.x + t.pos[0] - 2.0,
                rect.y + t.pos[1] - 2.0,
                w + 4.0,
                t.font_px * 1.35 + 4.0,
                bounds,
            );
            elements.push(ElementSig {
                hash: h,
                bounds: eb,
            });
        }

        LayerSnapshot {
            bounds,
            rect_hash,
            whole_hash: whole.finish(),
            elements,
        }
    }

    fn clamp_rect(&self, x: f32, y: f32, w: f32, h: f32) -> DamageRect {
        if !x.is_finite()
            || !y.is_finite()
            || !w.is_finite()
            || !h.is_finite()
            || w <= 0.0
            || h <= 0.0
        {
            return DamageRect::default();
        }
        let x0 = (x.floor() as i32).clamp(0, self.screen_w);
        let y0 = (y.floor() as i32).clamp(0, self.screen_h);
        let x1 = ((x + w).ceil() as i32).clamp(x0, self.screen_w);
        let y1 = ((y + h).ceil() as i32).clamp(y0, self.screen_h);
        if x1 <= x0 || y1 <= y0 {
            return DamageRect::default();
        }
        let mask = self.align_px - 1;
        let ax0 = x0 & !mask;
        let ay0 = y0 & !mask;
        let ax1 = ((x1 + mask) & !mask).min(self.screen_w);
        let ay1 = ((y1 + mask) & !mask).min(self.screen_h);
        DamageRect {
            x: ax0,
            y: ay0,
            w: (ax1 - ax0).max(0),
            h: (ay1 - ay0).max(0),
        }
    }

    fn clamp_to(&self, x: f32, y: f32, w: f32, h: f32, clip: DamageRect) -> DamageRect {
        let r = self.clamp_rect(x, y, w, h);
        let cx0 = r.x.max(clip.x);
        let cy0 = r.y.max(clip.y);
        let cx1 = (r.x + r.w).min(clip.x + clip.w);
        let cy1 = (r.y + r.h).min(clip.y + clip.h);
        DamageRect {
            x: cx0,
            y: cy0,
            w: (cx1 - cx0).max(0),
            h: (cy1 - cy0).max(0),
        }
    }
}

fn push_non_empty(out: &mut Vec<DamageRect>, r: DamageRect) {
    if r.w > 0 && r.h > 0 {
        out.push(r);
    }
}

/// Element-level multiset diff: emits exact bounding boxes of every added, removed, or changed
/// `UiRect`/`UiText` while leaving untouched sibling widgets completely undamaged.
fn diff_elements(old: &[ElementSig], new: &[ElementSig], out: &mut Vec<DamageRect>) {
    let mut old_counts: HashMap<u64, usize> = HashMap::with_capacity(old.len());
    for e in old {
        *old_counts.entry(e.hash).or_insert(0) += 1;
    }
    let mut new_counts: HashMap<u64, usize> = HashMap::with_capacity(new.len());
    for e in new {
        *new_counts.entry(e.hash).or_insert(0) += 1;
    }

    for e in old {
        let nc = new_counts.get(&e.hash).copied().unwrap_or(0);
        let oc = old_counts.get(&e.hash).copied().unwrap_or(0);
        if oc > nc {
            push_non_empty(out, e.bounds);
        }
    }
    for e in new {
        let oc = old_counts.get(&e.hash).copied().unwrap_or(0);
        let nc = new_counts.get(&e.hash).copied().unwrap_or(0);
        if nc > oc {
            push_non_empty(out, e.bounds);
        }
    }
}

fn rects_near_or_overlapping(a: DamageRect, b: DamageRect, pad: i32) -> bool {
    let p = i64::from(pad);
    let ax0 = i64::from(a.x);
    let ay0 = i64::from(a.y);
    let ax1 = ax0 + i64::from(a.w);
    let ay1 = ay0 + i64::from(a.h);
    let bx0 = i64::from(b.x);
    let by0 = i64::from(b.y);
    let bx1 = bx0 + i64::from(b.w);
    let by1 = by0 + i64::from(b.h);
    ax0 <= bx1 + p && bx0 <= ax1 + p && ay0 <= by1 + p && by0 <= ay1 + p
}

fn rect_union(a: DamageRect, b: DamageRect) -> DamageRect {
    let x0 = a.x.min(b.x);
    let y0 = a.y.min(b.y);
    let x1 = (a.x + a.w).max(b.x + b.w);
    let y1 = (a.y + a.h).max(b.y + b.h);
    DamageRect {
        x: x0,
        y: y0,
        w: x1 - x0,
        h: y1 - y0,
    }
}

/// Merges overlapping or adjacent (`<= 12 px` apart) rects iteratively without merging distant
/// regions (e.g. top bar and bottom dock remain disjoint rects).
fn coalesce_rects(mut rects: Vec<DamageRect>, screen_w: i32, screen_h: i32) -> Vec<DamageRect> {
    rects.retain(|r| r.w > 0 && r.h > 0);
    let mut changed = true;
    while changed {
        changed = false;
        let mut i = 0;
        while i < rects.len() {
            let mut j = i + 1;
            while j < rects.len() {
                if rects_near_or_overlapping(rects[i], rects[j], 12) {
                    let u = rect_union(rects[i], rects[j]);
                    let cx = u.x.clamp(0, screen_w);
                    let cy = u.y.clamp(0, screen_h);
                    rects[i] = DamageRect {
                        x: cx,
                        y: cy,
                        w: u.w.min(screen_w - cx),
                        h: u.h.min(screen_h - cy),
                    };
                    rects.swap_remove(j);
                    changed = true;
                } else {
                    j += 1;
                }
            }
            i += 1;
        }
    }
    rects
}

#[cfg(test)]
mod tests {
    use super::*;

    fn mk_rect(rect: [f32; 4], fill: [f32; 4]) -> UiRect {
        UiRect {
            rect,
            fill,
            border: [0.0, 0.0, 0.0, 1.0],
            border_width: 2.0,
            radius: 4.0,
            corners: 0,
            z: 1.0,
        }
    }

    fn mk_text(x: f32, y: f32, text: &str, font_px: f32) -> UiText {
        UiText::plain(
            [x, y],
            text,
            [0.0, 0.0, 0.0, 1.0],
            font_px,
            Some(400.0),
            2.0,
        )
    }

    #[test]
    fn identical_frame_emits_no_damage() {
        let mut dt = DamageTracker::new(1404, 1872, 0.52);
        let mut dl = UiDrawList::new(1404.0, 88.0);
        dl.rects.push(mk_rect([12.0, 12.0, 140.0, 60.0], [1.0; 4]));
        dl.texts.push(mk_text(30.0, 26.0, "FLEET", 26.0));
        let layers = [LayerDamageInput {
            id: 1,
            rect: Rect2D::new(0.0, 0.0, 1404.0, 88.0),
            draw_list: &dl,
        }];
        let first = dt.diff_and_commit(&[], &layers);
        assert_eq!(first, Some(vec![]));
        let second = dt.diff_and_commit(&[], &layers);
        assert_eq!(second, None);
    }

    #[test]
    fn single_button_change_damages_only_that_button() {
        let mut dt = DamageTracker::new(1404, 1872, 0.52);
        let mut dl1 = UiDrawList::new(1404.0, 88.0);
        dl1.rects.push(mk_rect([12.0, 12.0, 140.0, 60.0], [1.0; 4]));
        dl1.rects
            .push(mk_rect([1100.0, 12.0, 280.0, 60.0], [1.0; 4]));
        dl1.texts.push(mk_text(1120.0, 24.0, "08:29  80%", 24.0));

        let l1 = [LayerDamageInput {
            id: 1,
            rect: Rect2D::new(0.0, 0.0, 1404.0, 88.0),
            draw_list: &dl1,
        }];
        assert!(dt.diff_and_commit(&[], &l1).is_some());

        let mut dl2 = dl1.clone();
        dl2.texts[0].text = "08:30  80%".to_owned();
        let l2 = [LayerDamageInput {
            id: 1,
            rect: Rect2D::new(0.0, 0.0, 1404.0, 88.0),
            draw_list: &dl2,
        }];
        let dmg = dt.diff_and_commit(&[], &l2).expect("clock changed");
        assert_eq!(dmg.len(), 1);
        assert!(dmg[0].x >= 1100, "unexpected left damage: {:?}", dmg[0]);
        assert!(dmg[0].w <= 300, "damage wider than clock: {:?}", dmg[0]);
    }

    #[test]
    fn distant_top_and_bottom_changes_stay_disjoint() {
        let mut dt = DamageTracker::new(1404, 1872, 0.52);
        let mut top1 = UiDrawList::new(1404.0, 88.0);
        top1.texts.push(mk_text(1120.0, 24.0, "08:29", 24.0));
        let mut bot1 = UiDrawList::new(1404.0, 200.0);
        bot1.texts.push(mk_text(20.0, 20.0, "hello", 24.0));

        let l1 = [
            LayerDamageInput {
                id: 1,
                rect: Rect2D::new(0.0, 0.0, 1404.0, 88.0),
                draw_list: &top1,
            },
            LayerDamageInput {
                id: 2,
                rect: Rect2D::new(0.0, 1672.0, 1404.0, 200.0),
                draw_list: &bot1,
            },
        ];
        assert!(dt.diff_and_commit(&[], &l1).is_some());

        let mut top2 = top1.clone();
        top2.texts[0].text = "08:30".to_owned();
        let mut bot2 = bot1.clone();
        bot2.texts[0].text = "hello world".to_owned();
        let l2 = [
            LayerDamageInput {
                id: 1,
                rect: Rect2D::new(0.0, 0.0, 1404.0, 88.0),
                draw_list: &top2,
            },
            LayerDamageInput {
                id: 2,
                rect: Rect2D::new(0.0, 1672.0, 1404.0, 200.0),
                draw_list: &bot2,
            },
        ];
        let dmg = dt.diff_and_commit(&[], &l2).expect("both changed");
        assert_eq!(dmg.len(), 2, "should remain 2 disjoint rects: {dmg:?}");
    }

    #[test]
    fn sub_alignment_moves_and_draw_order_swaps_emit_damage() {
        let mut dt = DamageTracker::new(1404, 1872, 0.52);
        let mut dl = UiDrawList::new(100.0, 50.0);
        dl.rects
            .push(mk_rect([0.0, 0.0, 60.0, 40.0], [1.0, 0.0, 0.0, 1.0]));
        dl.rects
            .push(mk_rect([10.0, 0.0, 60.0, 40.0], [0.0, 1.0, 0.0, 1.0]));

        let w1 = [WindowDamageInput {
            id: 10,
            rect: Rect2D::new(1.0, 100.0, 98.0, 50.0),
            content_version: 1,
        }];
        let l1 = [LayerDamageInput {
            id: 1,
            rect: Rect2D::new(1.0, 0.0, 98.0, 50.0),
            draw_list: &dl,
        }];
        assert_eq!(dt.diff_and_commit(&w1, &l1), Some(vec![]));
        assert!(dt.layer_hash(1).is_some());

        // Sub-alignment window move (1px -> 2px inside 4px grid) must emit damage.
        let w2 = [WindowDamageInput {
            id: 10,
            rect: Rect2D::new(2.0, 100.0, 98.0, 50.0),
            content_version: 1,
        }];
        let wdmg = dt
            .diff_and_commit_partial(&w2, &[], true)
            .expect("sub-alignment window move must emit damage");
        assert_eq!(wdmg.len(), 1);

        // Sub-alignment layer move must emit damage.
        let l2 = [LayerDamageInput {
            id: 1,
            rect: Rect2D::new(2.0, 0.0, 98.0, 50.0),
            draw_list: &dl,
        }];
        let ldmg = dt
            .diff_and_commit(&w2, &l2)
            .expect("sub-alignment layer move must emit damage");
        assert_eq!(ldmg.len(), 1);

        // Swapping draw order of two equal-z overlapping rects must emit damage.
        let mut dl_swapped = dl.clone();
        dl_swapped.rects.swap(0, 1);
        let l3 = [LayerDamageInput {
            id: 1,
            rect: Rect2D::new(2.0, 0.0, 98.0, 50.0),
            draw_list: &dl_swapped,
        }];
        let sdmg = dt
            .diff_and_commit(&w2, &l3)
            .expect("equal-z draw order swap must emit damage");
        assert_eq!(sdmg.len(), 1);

        // invalidate_all forces full screen again.
        dt.invalidate_all();
        assert!(dt.is_force_full());
        assert_eq!(dt.diff_and_commit(&w2, &l3), Some(vec![]));
    }

    #[test]
    fn offscreen_zero_rects_alignment_limits_and_symmetric_coalescing() {
        let mut dt = DamageTracker::new(1366, 768, f32::NAN)
            .with_align_px(u32::MAX)
            .with_max_rects(2);
        let empty = UiDrawList::new(0.0, 0.0);
        assert_eq!(dt.diff_and_commit(&[], &[]), Some(vec![]));

        let w_bad = [
            WindowDamageInput {
                id: 1,
                rect: Rect2D::new(10.0, 10.0, 0.0, 0.0),
                content_version: 1,
            },
            WindowDamageInput {
                id: 2,
                rect: Rect2D::new(1500.0, 10.0, 100.0, 50.0),
                content_version: 1,
            },
        ];
        assert_eq!(
            dt.diff_and_commit(&w_bad, &[]),
            None,
            "zero-area and offscreen windows must not emit phantom edge damage"
        );
        let _ = empty;

        // Symmetric gap check: 20 px gap with pad=12 must be false in BOTH orders.
        let a = DamageRect {
            x: 0,
            y: 0,
            w: 10,
            h: 10,
        };
        let b = DamageRect {
            x: 30,
            y: 0,
            w: 10,
            h: 10,
        };
        assert!(!rects_near_or_overlapping(a, b, 12));
        assert!(!rects_near_or_overlapping(b, a, 12));
        // 12 px gap must be true in BOTH orders.
        let c = DamageRect {
            x: 22,
            y: 0,
            w: 10,
            h: 10,
        };
        assert!(rects_near_or_overlapping(a, c, 12));
        assert!(rects_near_or_overlapping(c, a, 12));
    }

    #[test]
    fn text_damage_rect_uses_display_columns_for_cjk_and_zwj() {
        // Without `max_width`, estimated width uses `text_display_cols`:
        // - "漢漢" = 2 chars but 4 display columns (wider than 2 ASCII chars "AA")
        // - "👨‍👩‍👧" = 5 scalar chars but 2 display columns (narrower than 5 ASCII chars "AAAAA")
        let measure_damage_w = |s: &str| -> i32 {
            let mut dt = DamageTracker::new(400, 80, 0.6).with_align_px(1);
            let empty = UiDrawList::new(400.0, 80.0);
            let mut with_text = UiDrawList::new(400.0, 80.0);
            with_text
                .texts
                .push(UiText::plain([10.0, 10.0], s, [1.0; 4], 20.0, None, 1.0));
            let rect = Rect2D::new(0.0, 0.0, 400.0, 80.0);
            let _ = dt.diff_and_commit(
                &[],
                &[LayerDamageInput {
                    id: 1,
                    rect,
                    draw_list: &empty,
                }],
            );
            let rects = dt
                .diff_and_commit(
                    &[],
                    &[LayerDamageInput {
                        id: 1,
                        rect,
                        draw_list: &with_text,
                    }],
                )
                .expect("text addition must emit damage");
            assert_eq!(rects.len(), 1, "{s:?}: {rects:?}");
            rects[0].w
        };
        let w_aa = measure_damage_w("AA");
        let w_cjk = measure_damage_w("漢漢");
        let w_zwj = measure_damage_w("👨\u{200D}👩\u{200D}👧");
        let w_5 = measure_damage_w("AAAAA");
        assert!(
            w_cjk > w_aa,
            "2 wide CJK chars (4 cols) must produce a wider damage box than 2 ASCII chars: {w_cjk} vs {w_aa}"
        );
        assert_eq!(
            w_zwj, w_aa,
            "single 2-col ZWJ cluster must match 2-col ASCII width, not 5 scalars ({w_5})"
        );
        assert!(w_zwj < w_5);
    }

    #[test]
    fn toggling_bold_or_italic_style_on_ui_text_emits_damage() {
        let mut dt = DamageTracker::new(400, 80, 0.6).with_align_px(1);
        let rect = Rect2D::new(0.0, 0.0, 400.0, 80.0);

        let mut plain = UiDrawList::new(400.0, 80.0);
        plain.texts.push(UiText::plain(
            [10.0, 10.0],
            "Hello",
            [1.0; 4],
            16.0,
            None,
            1.0,
        ));
        let _ = dt.diff_and_commit(
            &[],
            &[LayerDamageInput {
                id: 1,
                rect,
                draw_list: &plain,
            }],
        );

        let mut bold = plain.clone();
        bold.texts[0].style =
            Some(glyph_ui::TextStyle::monospace(16.0).with_weight(glyph_ui::FontWeight::Bold));
        let dmg_bold = dt.diff_and_commit(
            &[],
            &[LayerDamageInput {
                id: 1,
                rect,
                draw_list: &bold,
            }],
        );
        assert!(
            dmg_bold.is_some_and(|r| !r.is_empty()),
            "switching UiText to Bold must emit compositor damage"
        );

        let mut italic = bold.clone();
        italic.texts[0].style = Some(glyph_ui::TextStyle::monospace(16.0).with_italic(true));
        let dmg_italic = dt.diff_and_commit(
            &[],
            &[LayerDamageInput {
                id: 1,
                rect,
                draw_list: &italic,
            }],
        );
        assert!(
            dmg_italic.is_some_and(|r| !r.is_empty()),
            "switching UiText to Italic must emit compositor damage"
        );
    }
}
