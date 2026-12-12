//! Compact 2D box/flex/overlay layout primitives and two-pass solver for flat `glyph-ui` surfaces.

use serde::{Deserialize, Serialize};

/// Sizing constraint along one axis.
#[derive(Clone, Copy, Debug, Default, PartialEq, Serialize, Deserialize)]
pub enum Size {
    Fixed(f32),
    Fill {
        weight: f32,
    },
    #[default]
    Fit,
    Rel(f32),
}

/// Child layout direction inside a container.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub enum Flow {
    #[default]
    Row,
    Column,
    Overlay,
}

/// Cross-axis alignment (and both-axis alignment inside [`Flow::Overlay`]).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub enum Align {
    #[default]
    Start,
    Center,
    End,
    Stretch,
}

/// Four-sided padding or margin in logical pixels.
#[derive(Clone, Copy, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct Edges {
    pub top: f32,
    pub right: f32,
    pub bottom: f32,
    pub left: f32,
}

impl Edges {
    #[must_use]
    pub const fn all(v: f32) -> Self {
        Self {
            top: v,
            right: v,
            bottom: v,
            left: v,
        }
    }

    #[must_use]
    pub const fn xy(x: f32, y: f32) -> Self {
        Self {
            top: y,
            right: x,
            bottom: y,
            left: x,
        }
    }

    #[must_use]
    pub fn horizontal(&self) -> f32 {
        clean_non_neg(self.left) + clean_non_neg(self.right)
    }

    #[must_use]
    pub fn vertical(&self) -> f32 {
        clean_non_neg(self.top) + clean_non_neg(self.bottom)
    }
}

/// Box walk constraints (size, min/max, margin).
#[derive(Clone, Copy, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct Walk {
    pub width: Size,
    pub height: Size,
    pub min_width: f32,
    pub min_height: f32,
    pub max_width: Option<f32>,
    pub max_height: Option<f32>,
    pub margin: Edges,
}

impl Walk {
    #[must_use]
    pub const fn fixed(width: f32, height: f32) -> Self {
        Self {
            width: Size::Fixed(width),
            height: Size::Fixed(height),
            min_width: 0.0,
            min_height: 0.0,
            max_width: None,
            max_height: None,
            margin: Edges::all(0.0),
        }
    }

    #[must_use]
    pub const fn fill() -> Self {
        Self {
            width: Size::Fill { weight: 1.0 },
            height: Size::Fill { weight: 1.0 },
            min_width: 0.0,
            min_height: 0.0,
            max_width: None,
            max_height: None,
            margin: Edges::all(0.0),
        }
    }

    #[must_use]
    pub const fn fit() -> Self {
        Self {
            width: Size::Fit,
            height: Size::Fit,
            min_width: 0.0,
            min_height: 0.0,
            max_width: None,
            max_height: None,
            margin: Edges::all(0.0),
        }
    }
}

/// Layout tree node consumed by [`solve_layout`].
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct LayoutNode {
    pub id: String,
    pub walk: Walk,
    pub flow: Flow,
    pub align: Align,
    pub padding: Edges,
    pub gap: f32,
    pub intrinsic: (f32, f32),
    pub children: Vec<LayoutNode>,
}

impl LayoutNode {
    #[must_use]
    pub fn new(id: impl Into<String>) -> Self {
        Self {
            id: id.into(),
            ..Self::default()
        }
    }

    #[must_use]
    pub const fn with_walk(mut self, walk: Walk) -> Self {
        self.walk = walk;
        self
    }

    #[must_use]
    pub const fn with_flow(mut self, flow: Flow) -> Self {
        self.flow = flow;
        self
    }

    #[must_use]
    pub const fn with_align(mut self, align: Align) -> Self {
        self.align = align;
        self
    }

    #[must_use]
    pub const fn with_padding(mut self, padding: Edges) -> Self {
        self.padding = padding;
        self
    }

    #[must_use]
    pub const fn with_gap(mut self, gap: f32) -> Self {
        self.gap = gap;
        self
    }

    #[must_use]
    pub const fn with_intrinsic(mut self, w: f32, h: f32) -> Self {
        self.intrinsic = (w, h);
        self
    }

    #[must_use]
    pub fn with_child(mut self, child: LayoutNode) -> Self {
        self.children.push(child);
        self
    }

    #[must_use]
    pub fn with_children(mut self, children: Vec<LayoutNode>) -> Self {
        self.children = children;
        self
    }
}

/// Solved rectangle for a [`LayoutNode`] in surface-local logical px (`[x, y, w, h]`).
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct SolvedRect {
    pub id: String,
    pub rect: [f32; 4],
}

/// Look up the first solved rectangle matching `id`.
#[must_use]
pub fn find_rect(solved: &[SolvedRect], id: &str) -> Option<[f32; 4]> {
    solved.iter().find(|r| r.id == id).map(|r| r.rect)
}

#[inline]
pub(crate) fn clean_non_neg(v: f32) -> f32 {
    if v.is_finite() && v > 0.0 {
        v
    } else {
        0.0
    }
}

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

struct MeasuredNode {
    /// Shrink-wrapped (Fit) border-box size of this node, clamped to min/max.
    fit_size: (f32, f32),
    /// Contribution of this node during parent Fit measurement (`Fixed`/`Rel` resolved; `Fit`/`Fill` use `fit_size`).
    measured_size: (f32, f32),
    children: Vec<MeasuredNode>,
}

/// Pass 1: recursively measure intrinsic / `Fit` sizes bottom-up.
fn measure_tree(node: &LayoutNode, parent_inner: (f32, f32)) -> MeasuredNode {
    let pad_x = node.padding.horizontal();
    let pad_y = node.padding.vertical();
    let margin_x = node.walk.margin.horizontal();
    let margin_y = node.walk.margin.vertical();
    let gap = clean_non_neg(node.gap);

    let est_w = match node.walk.width {
        Size::Fixed(v) => clamp_axis(v, node.walk.min_width, node.walk.max_width),
        Size::Rel(f) => clamp_axis(
            parent_inner.0 * clean_non_neg(f),
            node.walk.min_width,
            node.walk.max_width,
        ),
        Size::Fill { .. } | Size::Fit => (parent_inner.0 - margin_x).max(0.0),
    };
    let est_h = match node.walk.height {
        Size::Fixed(v) => clamp_axis(v, node.walk.min_height, node.walk.max_height),
        Size::Rel(f) => clamp_axis(
            parent_inner.1 * clean_non_neg(f),
            node.walk.min_height,
            node.walk.max_height,
        ),
        Size::Fill { .. } | Size::Fit => (parent_inner.1 - margin_y).max(0.0),
    };
    let child_avail = ((est_w - pad_x).max(0.0), (est_h - pad_y).max(0.0));

    let mut measured_children = Vec::with_capacity(node.children.len());
    let mut children_w = 0.0_f32;
    let mut children_h = 0.0_f32;

    for (idx, child) in node.children.iter().enumerate() {
        let mc = measure_tree(child, child_avail);
        let outer_w = mc.measured_size.0 + child.walk.margin.horizontal();
        let outer_h = mc.measured_size.1 + child.walk.margin.vertical();
        match node.flow {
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
        measured_children.push(mc);
    }

    let content_w = children_w.max(clean_non_neg(node.intrinsic.0));
    let content_h = children_h.max(clean_non_neg(node.intrinsic.1));
    let fit_w = clamp_axis(content_w + pad_x, node.walk.min_width, node.walk.max_width);
    let fit_h = clamp_axis(
        content_h + pad_y,
        node.walk.min_height,
        node.walk.max_height,
    );

    let measured_w = match node.walk.width {
        Size::Fixed(v) => clamp_axis(v, node.walk.min_width, node.walk.max_width),
        Size::Rel(f) => clamp_axis(
            parent_inner.0 * clean_non_neg(f),
            node.walk.min_width,
            node.walk.max_width,
        ),
        Size::Fit | Size::Fill { .. } => fit_w,
    };
    let measured_h = match node.walk.height {
        Size::Fixed(v) => clamp_axis(v, node.walk.min_height, node.walk.max_height),
        Size::Rel(f) => clamp_axis(
            parent_inner.1 * clean_non_neg(f),
            node.walk.min_height,
            node.walk.max_height,
        ),
        Size::Fit | Size::Fill { .. } => fit_h,
    };

    MeasuredNode {
        fit_size: (fit_w, fit_h),
        measured_size: (measured_w, measured_h),
        children: measured_children,
    }
}

struct FillItem {
    weight: f32,
    min: f32,
    max: Option<f32>,
}

/// Distribute `remaining` main-axis space across `Fill` items proportionally by weight,
/// freezing any item clamped by its `min`/`max` constraint and redistributing the slack.
fn distribute_fill(remaining: f32, items: &[FillItem]) -> Vec<f32> {
    let mut results = vec![0.0_f32; items.len()];
    let mut frozen = vec![false; items.len()];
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
        let total_weight: f32 = items
            .iter()
            .enumerate()
            .filter(|(i, _)| !frozen[*i])
            .map(|(_, it)| it.weight)
            .sum();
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
        let mut active = Vec::new();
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
            for &(i, raw, clamped) in &active {
                if (clamped - raw).abs() > 1e-5 {
                    results[i] = clamped;
                    frozen[i] = true;
                    rem = (rem - clamped).max(0.0);
                    froze_any = true;
                }
            }
            if !froze_any {
                for (i, _, clamped) in active {
                    results[i] = clamped;
                }
                break;
            }
        } else if total_violation > 0.0 {
            let mut froze_any = false;
            for &(i, raw, clamped) in &active {
                if clamped > raw + 1e-5 {
                    results[i] = clamped;
                    frozen[i] = true;
                    rem = (rem - clamped).max(0.0);
                    froze_any = true;
                }
            }
            if !froze_any {
                for (i, _, clamped) in active {
                    results[i] = clamped;
                }
                break;
            }
        } else {
            let mut froze_any = false;
            for &(i, raw, clamped) in &active {
                if clamped < raw - 1e-5 {
                    results[i] = clamped;
                    frozen[i] = true;
                    rem = (rem - clamped).max(0.0);
                    froze_any = true;
                }
            }
            if !froze_any {
                for (i, _, clamped) in active {
                    results[i] = clamped;
                }
                break;
            }
        }
    }

    results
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

/// Pass 2: recursively place nodes top-down into resolved rectangles.
fn place_tree(
    node: &LayoutNode,
    measured: &MeasuredNode,
    rect: [f32; 4],
    out: &mut Vec<SolvedRect>,
) {
    out.push(SolvedRect {
        id: node.id.clone(),
        rect,
    });
    if node.children.is_empty() {
        return;
    }

    let pad_l = clean_non_neg(node.padding.left);
    let pad_r = clean_non_neg(node.padding.right);
    let pad_t = clean_non_neg(node.padding.top);
    let pad_b = clean_non_neg(node.padding.bottom);
    let inner_x = rect[0] + pad_l;
    let inner_y = rect[1] + pad_t;
    let inner_w = (rect[2] - pad_l - pad_r).max(0.0);
    let inner_h = (rect[3] - pad_t - pad_b).max(0.0);
    let gap = clean_non_neg(node.gap);
    let n = node.children.len();
    let total_gaps = if n > 1 { gap * (n - 1) as f32 } else { 0.0 };

    match node.flow {
        Flow::Row => {
            let mut widths = vec![0.0_f32; n];
            let mut fill_indices = Vec::new();
            let mut fill_items = Vec::new();
            let mut used_w = total_gaps;

            for (i, (child, mc)) in node.children.iter().zip(&measured.children).enumerate() {
                used_w += child.walk.margin.horizontal();
                match child.walk.width {
                    Size::Fixed(v) => {
                        let w = clamp_axis(v, child.walk.min_width, child.walk.max_width);
                        widths[i] = w;
                        used_w += w;
                    }
                    Size::Rel(f) => {
                        let w = clamp_axis(
                            inner_w * clean_non_neg(f),
                            child.walk.min_width,
                            child.walk.max_width,
                        );
                        widths[i] = w;
                        used_w += w;
                    }
                    Size::Fit => {
                        let w = mc.fit_size.0;
                        widths[i] = w;
                        used_w += w;
                    }
                    Size::Fill { weight } => {
                        fill_indices.push(i);
                        fill_items.push(FillItem {
                            weight,
                            min: child.walk.min_width,
                            max: child.walk.max_width,
                        });
                    }
                }
            }

            if !fill_items.is_empty() {
                let rem_w = (inner_w - used_w).max(0.0);
                let fill_widths = distribute_fill(rem_w, &fill_items);
                for (slot, w) in fill_indices.into_iter().zip(fill_widths) {
                    widths[slot] = w;
                }
            }

            let mut cursor_x = inner_x;
            for (i, (child, mc)) in node.children.iter().zip(&measured.children).enumerate() {
                let ml = clean_non_neg(child.walk.margin.left);
                let mr = clean_non_neg(child.walk.margin.right);
                let mt = clean_non_neg(child.walk.margin.top);
                let mb = clean_non_neg(child.walk.margin.bottom);
                let avail_cross = (inner_h - mt - mb).max(0.0);

                let cw = widths[i];
                let ch = match child.walk.height {
                    Size::Fixed(v) => clamp_axis(v, child.walk.min_height, child.walk.max_height),
                    Size::Rel(f) => clamp_axis(
                        inner_h * clean_non_neg(f),
                        child.walk.min_height,
                        child.walk.max_height,
                    ),
                    Size::Fill { .. } => {
                        clamp_axis(avail_cross, child.walk.min_height, child.walk.max_height)
                    }
                    Size::Fit => {
                        if node.align == Align::Stretch {
                            clamp_axis(avail_cross, child.walk.min_height, child.walk.max_height)
                        } else {
                            mc.fit_size.1
                        }
                    }
                };

                let cx = cursor_x + ml;
                let cy = inner_y + mt + align_offset(node.align, avail_cross, ch);
                place_tree(child, mc, [cx, cy, cw, ch], out);
                cursor_x = cx + cw + mr + gap;
            }
        }
        Flow::Column => {
            let mut heights = vec![0.0_f32; n];
            let mut fill_indices = Vec::new();
            let mut fill_items = Vec::new();
            let mut used_h = total_gaps;

            for (i, (child, mc)) in node.children.iter().zip(&measured.children).enumerate() {
                used_h += child.walk.margin.vertical();
                match child.walk.height {
                    Size::Fixed(v) => {
                        let h = clamp_axis(v, child.walk.min_height, child.walk.max_height);
                        heights[i] = h;
                        used_h += h;
                    }
                    Size::Rel(f) => {
                        let h = clamp_axis(
                            inner_h * clean_non_neg(f),
                            child.walk.min_height,
                            child.walk.max_height,
                        );
                        heights[i] = h;
                        used_h += h;
                    }
                    Size::Fit => {
                        let h = mc.fit_size.1;
                        heights[i] = h;
                        used_h += h;
                    }
                    Size::Fill { weight } => {
                        fill_indices.push(i);
                        fill_items.push(FillItem {
                            weight,
                            min: child.walk.min_height,
                            max: child.walk.max_height,
                        });
                    }
                }
            }

            if !fill_items.is_empty() {
                let rem_h = (inner_h - used_h).max(0.0);
                let fill_heights = distribute_fill(rem_h, &fill_items);
                for (slot, h) in fill_indices.into_iter().zip(fill_heights) {
                    heights[slot] = h;
                }
            }

            let mut cursor_y = inner_y;
            for (i, (child, mc)) in node.children.iter().zip(&measured.children).enumerate() {
                let ml = clean_non_neg(child.walk.margin.left);
                let mr = clean_non_neg(child.walk.margin.right);
                let mt = clean_non_neg(child.walk.margin.top);
                let mb = clean_non_neg(child.walk.margin.bottom);
                let avail_cross = (inner_w - ml - mr).max(0.0);

                let ch = heights[i];
                let cw = match child.walk.width {
                    Size::Fixed(v) => clamp_axis(v, child.walk.min_width, child.walk.max_width),
                    Size::Rel(f) => clamp_axis(
                        inner_w * clean_non_neg(f),
                        child.walk.min_width,
                        child.walk.max_width,
                    ),
                    Size::Fill { .. } => {
                        clamp_axis(avail_cross, child.walk.min_width, child.walk.max_width)
                    }
                    Size::Fit => {
                        if node.align == Align::Stretch {
                            clamp_axis(avail_cross, child.walk.min_width, child.walk.max_width)
                        } else {
                            mc.fit_size.0
                        }
                    }
                };

                let cx = inner_x + ml + align_offset(node.align, avail_cross, cw);
                let cy = cursor_y + mt;
                place_tree(child, mc, [cx, cy, cw, ch], out);
                cursor_y = cy + ch + mb + gap;
            }
        }
        Flow::Overlay => {
            for (child, mc) in node.children.iter().zip(&measured.children) {
                let ml = clean_non_neg(child.walk.margin.left);
                let mr = clean_non_neg(child.walk.margin.right);
                let mt = clean_non_neg(child.walk.margin.top);
                let mb = clean_non_neg(child.walk.margin.bottom);
                let avail_w = (inner_w - ml - mr).max(0.0);
                let avail_h = (inner_h - mt - mb).max(0.0);

                let cw = match child.walk.width {
                    Size::Fixed(v) => clamp_axis(v, child.walk.min_width, child.walk.max_width),
                    Size::Rel(f) => clamp_axis(
                        inner_w * clean_non_neg(f),
                        child.walk.min_width,
                        child.walk.max_width,
                    ),
                    Size::Fill { .. } => {
                        clamp_axis(avail_w, child.walk.min_width, child.walk.max_width)
                    }
                    Size::Fit => {
                        if node.align == Align::Stretch {
                            clamp_axis(avail_w, child.walk.min_width, child.walk.max_width)
                        } else {
                            mc.fit_size.0
                        }
                    }
                };
                let ch = match child.walk.height {
                    Size::Fixed(v) => clamp_axis(v, child.walk.min_height, child.walk.max_height),
                    Size::Rel(f) => clamp_axis(
                        inner_h * clean_non_neg(f),
                        child.walk.min_height,
                        child.walk.max_height,
                    ),
                    Size::Fill { .. } => {
                        clamp_axis(avail_h, child.walk.min_height, child.walk.max_height)
                    }
                    Size::Fit => {
                        if node.align == Align::Stretch {
                            clamp_axis(avail_h, child.walk.min_height, child.walk.max_height)
                        } else {
                            mc.fit_size.1
                        }
                    }
                };

                let cx = inner_x + ml + align_offset(node.align, avail_w, cw);
                let cy = inner_y + mt + align_offset(node.align, avail_h, ch);
                place_tree(child, mc, [cx, cy, cw, ch], out);
            }
        }
    }
}

/// Two-pass recursive 2D box/flex/overlay layout solver.
///
/// Returns solved rectangles in pre-order (root first, followed by each child subtree).
#[must_use]
pub fn solve_layout(root: &LayoutNode, available: (f32, f32)) -> Vec<SolvedRect> {
    let avail = (clean_non_neg(available.0), clean_non_neg(available.1));
    let measured = measure_tree(root, avail);

    let ml = clean_non_neg(root.walk.margin.left);
    let mr = clean_non_neg(root.walk.margin.right);
    let mt = clean_non_neg(root.walk.margin.top);
    let mb = clean_non_neg(root.walk.margin.bottom);

    let root_w = match root.walk.width {
        Size::Fixed(v) => clamp_axis(v, root.walk.min_width, root.walk.max_width),
        Size::Rel(f) => clamp_axis(
            avail.0 * clean_non_neg(f),
            root.walk.min_width,
            root.walk.max_width,
        ),
        Size::Fill { .. } => clamp_axis(
            (avail.0 - ml - mr).max(0.0),
            root.walk.min_width,
            root.walk.max_width,
        ),
        Size::Fit => measured.fit_size.0,
    };
    let root_h = match root.walk.height {
        Size::Fixed(v) => clamp_axis(v, root.walk.min_height, root.walk.max_height),
        Size::Rel(f) => clamp_axis(
            avail.1 * clean_non_neg(f),
            root.walk.min_height,
            root.walk.max_height,
        ),
        Size::Fill { .. } => clamp_axis(
            (avail.1 - mt - mb).max(0.0),
            root.walk.min_height,
            root.walk.max_height,
        ),
        Size::Fit => measured.fit_size.1,
    };

    let mut out = Vec::new();
    place_tree(root, &measured, [ml, mt, root_w, root_h], &mut out);
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn approx(a: f32, b: f32) {
        assert!((a - b).abs() < 1e-3, "expected {a} ≈ {b}");
    }

    fn assert_rect_approx(actual: [f32; 4], expected: [f32; 4]) {
        for (i, (a, e)) in actual.iter().zip(expected.iter()).enumerate() {
            assert!(
                (a - e).abs() < 1e-3,
                "rect[{i}]: expected {e}, got {a} (actual={actual:?}, expected={expected:?})"
            );
        }
    }

    #[test]
    fn row_fixed_and_fill_weights() {
        let root = LayoutNode::new("root")
            .with_flow(Flow::Row)
            .with_align(Align::Stretch)
            .with_padding(Edges::xy(10.0, 4.0))
            .with_gap(10.0)
            .with_walk(Walk::fixed(400.0, 40.0))
            .with_children(vec![
                LayoutNode::new("fixed").with_walk(Walk {
                    width: Size::Fixed(60.0),
                    height: Size::Fill { weight: 1.0 },
                    ..Walk::default()
                }),
                LayoutNode::new("fill1").with_walk(Walk {
                    width: Size::Fill { weight: 1.0 },
                    height: Size::Fill { weight: 1.0 },
                    ..Walk::default()
                }),
                LayoutNode::new("fill3").with_walk(Walk {
                    width: Size::Fill { weight: 3.0 },
                    height: Size::Fill { weight: 1.0 },
                    ..Walk::default()
                }),
            ]);

        // Inner width = 400 - 20 = 380; gaps = 20; fixed = 60 -> remaining = 300 (75 + 225).
        let solved = solve_layout(&root, (400.0, 40.0));
        assert_rect_approx(find_rect(&solved, "root").unwrap(), [0.0, 0.0, 400.0, 40.0]);
        assert_rect_approx(
            find_rect(&solved, "fixed").unwrap(),
            [10.0, 4.0, 60.0, 32.0],
        );
        assert_rect_approx(
            find_rect(&solved, "fill1").unwrap(),
            [80.0, 4.0, 75.0, 32.0],
        );
        assert_rect_approx(
            find_rect(&solved, "fill3").unwrap(),
            [165.0, 4.0, 225.0, 32.0],
        );
    }

    #[test]
    fn column_cross_axis_alignments() {
        for (align, expected_x, expected_w) in [
            (Align::Start, 10.0, 80.0),
            (Align::Center, 60.0, 80.0),
            (Align::End, 110.0, 80.0),
            (Align::Stretch, 10.0, 180.0),
        ] {
            let root = LayoutNode::new("col")
                .with_flow(Flow::Column)
                .with_align(align)
                .with_padding(Edges::all(10.0))
                .with_gap(5.0)
                .with_walk(Walk::fixed(200.0, 120.0))
                .with_children(vec![
                    LayoutNode::new("child")
                        .with_intrinsic(80.0, 20.0)
                        .with_walk(Walk::fit()),
                    LayoutNode::new("tail").with_walk(Walk {
                        width: Size::Fixed(40.0),
                        height: Size::Fill { weight: 1.0 },
                        ..Walk::default()
                    }),
                ]);

            let solved = solve_layout(&root, (200.0, 120.0));
            assert_rect_approx(
                find_rect(&solved, "child").unwrap(),
                [expected_x, 10.0, expected_w, 20.0],
            );
            // Remaining height = 100 - 20 - 5 = 75.
            let tail = find_rect(&solved, "tail").unwrap();
            approx(tail[1], 35.0);
            approx(tail[3], 75.0);
        }
    }

    #[test]
    fn overlay_stacks_with_alignment() {
        let root = LayoutNode::new("overlay")
            .with_flow(Flow::Overlay)
            .with_align(Align::Center)
            .with_padding(Edges::all(10.0))
            .with_walk(Walk::fixed(220.0, 120.0))
            .with_children(vec![
                LayoutNode::new("bg").with_walk(Walk::fill()),
                LayoutNode::new("card").with_walk(Walk::fixed(100.0, 40.0)),
            ]);

        let solved = solve_layout(&root, (220.0, 120.0));
        assert_rect_approx(
            find_rect(&solved, "bg").unwrap(),
            [10.0, 10.0, 200.0, 100.0],
        );
        assert_rect_approx(
            find_rect(&solved, "card").unwrap(),
            [60.0, 40.0, 100.0, 40.0],
        );

        let end_root = root.with_align(Align::End);
        let solved_end = solve_layout(&end_root, (220.0, 120.0));
        assert_rect_approx(
            find_rect(&solved_end, "card").unwrap(),
            [110.0, 70.0, 100.0, 40.0],
        );
    }

    #[test]
    fn fit_container_shrink_wraps_children_padding_margins_and_gaps() {
        let root = LayoutNode::new("fit_row")
            .with_flow(Flow::Row)
            .with_padding(Edges::xy(12.0, 6.0))
            .with_gap(8.0)
            .with_walk(Walk::fit())
            .with_children(vec![
                LayoutNode::new("a")
                    .with_intrinsic(40.0, 20.0)
                    .with_walk(Walk {
                        width: Size::Fit,
                        height: Size::Fit,
                        margin: Edges::xy(2.0, 3.0),
                        ..Walk::default()
                    }),
                LayoutNode::new("b").with_walk(Walk::fixed(50.0, 30.0)),
            ]);

        // Width: pad_x(24) + (40 + 4) + gap(8) + 50 = 126.
        // Height: pad_y(12) + max(20 + 6, 30) = 42.
        let solved = solve_layout(&root, (500.0, 500.0));
        assert_rect_approx(
            find_rect(&solved, "fit_row").unwrap(),
            [0.0, 0.0, 126.0, 42.0],
        );
        assert_rect_approx(find_rect(&solved, "a").unwrap(), [14.0, 9.0, 40.0, 20.0]);
        assert_rect_approx(find_rect(&solved, "b").unwrap(), [64.0, 6.0, 50.0, 30.0]);
    }

    #[test]
    fn rel_sizing_resolves_fraction_of_parent_inner_extent() {
        let root = LayoutNode::new("root")
            .with_flow(Flow::Row)
            .with_padding(Edges::xy(20.0, 10.0))
            .with_walk(Walk::fixed(240.0, 120.0))
            .with_children(vec![
                LayoutNode::new("left").with_walk(Walk {
                    width: Size::Rel(0.25),
                    height: Size::Rel(0.5),
                    ..Walk::default()
                }),
                LayoutNode::new("right").with_walk(Walk {
                    width: Size::Rel(0.75),
                    height: Size::Rel(1.0),
                    ..Walk::default()
                }),
            ]);

        // Inner = 200 x 100.
        let solved = solve_layout(&root, (240.0, 120.0));
        assert_rect_approx(
            find_rect(&solved, "left").unwrap(),
            [20.0, 10.0, 50.0, 50.0],
        );
        assert_rect_approx(
            find_rect(&solved, "right").unwrap(),
            [70.0, 10.0, 150.0, 100.0],
        );
    }

    #[test]
    fn fill_min_max_clamping_redistributes_remaining_space() {
        let root = LayoutNode::new("root")
            .with_flow(Flow::Row)
            .with_walk(Walk::fixed(200.0, 30.0))
            .with_children(vec![
                LayoutNode::new("capped").with_walk(Walk {
                    width: Size::Fill { weight: 1.0 },
                    height: Size::Fill { weight: 1.0 },
                    max_width: Some(40.0),
                    ..Walk::default()
                }),
                LayoutNode::new("flex").with_walk(Walk {
                    width: Size::Fill { weight: 1.0 },
                    height: Size::Fill { weight: 1.0 },
                    ..Walk::default()
                }),
            ]);

        let solved = solve_layout(&root, (200.0, 30.0));
        assert_rect_approx(
            find_rect(&solved, "capped").unwrap(),
            [0.0, 0.0, 40.0, 30.0],
        );
        assert_rect_approx(
            find_rect(&solved, "flex").unwrap(),
            [40.0, 0.0, 160.0, 30.0],
        );

        // Min-clamped child steals minimum, leaving the remainder for the sibling.
        let root_min = LayoutNode::new("root_min")
            .with_flow(Flow::Row)
            .with_walk(Walk::fixed(100.0, 30.0))
            .with_children(vec![
                LayoutNode::new("floored").with_walk(Walk {
                    width: Size::Fill { weight: 1.0 },
                    height: Size::Fill { weight: 1.0 },
                    min_width: 70.0,
                    ..Walk::default()
                }),
                LayoutNode::new("rest").with_walk(Walk {
                    width: Size::Fill { weight: 1.0 },
                    height: Size::Fill { weight: 1.0 },
                    ..Walk::default()
                }),
            ]);
        let solved_min = solve_layout(&root_min, (100.0, 30.0));
        assert_rect_approx(
            find_rect(&solved_min, "floored").unwrap(),
            [0.0, 0.0, 70.0, 30.0],
        );
        assert_rect_approx(
            find_rect(&solved_min, "rest").unwrap(),
            [70.0, 0.0, 30.0, 30.0],
        );
    }

    #[test]
    fn nested_column_row_overlay_tree() {
        let root = LayoutNode::new("page")
            .with_flow(Flow::Column)
            .with_align(Align::Stretch)
            .with_padding(Edges::all(8.0))
            .with_gap(8.0)
            .with_walk(Walk::fill())
            .with_children(vec![
                LayoutNode::new("header")
                    .with_flow(Flow::Row)
                    .with_align(Align::Center)
                    .with_padding(Edges::xy(6.0, 2.0))
                    .with_gap(6.0)
                    .with_walk(Walk {
                        width: Size::Fill { weight: 1.0 },
                        height: Size::Fixed(30.0),
                        ..Walk::default()
                    })
                    .with_children(vec![
                        LayoutNode::new("logo").with_walk(Walk::fixed(24.0, 20.0)),
                        LayoutNode::new("title").with_walk(Walk::fill()),
                    ]),
                LayoutNode::new("body")
                    .with_flow(Flow::Overlay)
                    .with_align(Align::Center)
                    .with_walk(Walk::fill())
                    .with_children(vec![LayoutNode::new("modal").with_walk(Walk {
                        width: Size::Rel(0.5),
                        height: Size::Fixed(60.0),
                        ..Walk::default()
                    })]),
            ]);

        // Page: 316 x 216 -> inner 300 x 200.
        // Header: [8, 8, 300, 30] -> inner [14, 10, 288, 26].
        //   logo: [14, 13, 24, 20] (centered vertically in 26px).
        //   title: [44, 10, 258, 26].
        // Body: [8, 46, 300, 162].
        //   modal: 50% of 300 = 150 wide, 60 tall, centered -> [8 + 75, 46 + 51, 150, 60].
        let solved = solve_layout(&root, (316.0, 216.0));
        assert_rect_approx(
            find_rect(&solved, "logo").unwrap(),
            [14.0, 13.0, 24.0, 20.0],
        );
        assert_rect_approx(
            find_rect(&solved, "title").unwrap(),
            [44.0, 10.0, 258.0, 26.0],
        );
        assert_rect_approx(
            find_rect(&solved, "modal").unwrap(),
            [83.0, 97.0, 150.0, 60.0],
        );
    }

    #[test]
    fn degenerate_available_produces_no_nan_or_negative() {
        let root = LayoutNode::new("root")
            .with_flow(Flow::Row)
            .with_padding(Edges::all(10.0))
            .with_gap(6.0)
            .with_walk(Walk::fill())
            .with_children(vec![
                LayoutNode::new("a").with_walk(Walk::fill()),
                LayoutNode::new("b").with_walk(Walk {
                    width: Size::Rel(0.5),
                    height: Size::Rel(0.5),
                    ..Walk::default()
                }),
            ]);

        for avail in [
            (0.0, 0.0),
            (-20.0, -10.0),
            (f32::NAN, f32::INFINITY),
            (4.0, 4.0),
        ] {
            let solved = solve_layout(&root, avail);
            for item in solved {
                for v in item.rect {
                    assert!(
                        v.is_finite() && v >= 0.0,
                        "bad rect for {avail:?}: {item:?}"
                    );
                }
            }
        }
    }

    #[test]
    fn distribute_fill_terminates_on_sub_epsilon_violations_and_overflow_weights() {
        // 10 items each 5e-6 below min_width -> total violation 5e-5 > 1e-5, individual delta <= 1e-5.
        let children: Vec<LayoutNode> = (0..10)
            .map(|i| {
                LayoutNode::new(format!("c{i}")).with_walk(Walk {
                    width: Size::Fill { weight: 1.0 },
                    height: Size::Fixed(20.0),
                    min_width: 10.000_005,
                    ..Walk::default()
                })
            })
            .collect();
        let root = LayoutNode::new("root")
            .with_flow(Flow::Row)
            .with_walk(Walk::fill())
            .with_children(children);
        let solved = solve_layout(&root, (100.0, 20.0));
        assert_eq!(solved.len(), 11);
        for item in &solved[1..] {
            assert!(item.rect[2].is_finite() && item.rect[2] >= 10.0);
        }

        // Huge finite weights whose sum overflows to infinity must not panic or spin.
        let overflow_root = LayoutNode::new("overflow")
            .with_flow(Flow::Row)
            .with_walk(Walk::fill())
            .with_children(vec![
                LayoutNode::new("a").with_walk(Walk {
                    width: Size::Fill { weight: f32::MAX },
                    height: Size::Fixed(10.0),
                    min_width: 5.0,
                    ..Walk::default()
                }),
                LayoutNode::new("b").with_walk(Walk {
                    width: Size::Fill { weight: f32::MAX },
                    height: Size::Fixed(10.0),
                    min_width: 5.0,
                    ..Walk::default()
                }),
            ]);
        let solved2 = solve_layout(&overflow_root, (100.0, 10.0));
        assert_eq!(solved2.len(), 3);
    }
}
