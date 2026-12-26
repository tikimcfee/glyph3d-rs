//! Template layout lowering, draw-list painting, and screen-edge anchoring for [`UiTemplate`].

use super::expr_eval::ProbeExpr;
use super::probe::interpolate_template_str;
use super::schema::{eval_guard, ColorSpec, NodeBudget, TemplateAnchor, TemplateNode, UiTemplate};
use crate::draw::{UiDrawList, UiHitBox, UiRect, UiText};
use crate::layout::{
    clean_non_neg, find_rect, solve_layout, Edges, Flow, LayoutNode, Size, SolvedRect, Walk,
};
use crate::plugin_wire::{
    validate_draw_list, MAX_PLUGIN_CANVAS_PX, MAX_PLUGIN_FONT_PX, MIN_PLUGIN_FONT_PX,
};
use crate::theme::ThemeTokens;

/// Line-height factor applied to `font_px` when sizing text rows.
const TEXT_LINE_HEIGHT: f32 = 1.3;
/// Approximate advance per character as a fraction of `font_px` (monospace-ish estimate).
/// Default [`TemplateNode::Bar`] track width and height (px).
const DEFAULT_BAR_SIZE: (f32, f32) = (120.0, 8.0);
/// Gap between a bar track and its label (px).
const BAR_LABEL_GAP: f32 = 6.0;

/// What to draw for one visible [`TemplateNode`] once its rectangle is solved.
enum NodeDraw {
    Box {
        bg: Option<[f32; 4]>,
        border: Option<[f32; 4]>,
        border_width: f32,
        radius: f32,
        hit_id: Option<String>,
    },
    Text {
        text: String,
        color: [f32; 4],
        font_px: f32,
        align_right: bool,
        max_width: Option<f32>,
    },
    Bar {
        ratio: f32,
        bar_size: (f32, f32),
        fill: [f32; 4],
        track: [f32; 4],
        radius: Option<f32>,
        label: Option<String>,
        font_px: f32,
        color: [f32; 4],
    },
    Spacer,
}

/// Lowers a [`TemplateNode`] tree into a [`LayoutNode`] tree plus per-node draw records,
/// evaluating guards, colors, and interpolations exactly once per render.
struct Lowering<'a> {
    data: &'a serde_json::Value,
    theme: &'a ThemeTokens,
    budget: NodeBudget,
    /// `(depth, draw)` indexed by the `n{index}` layout id.
    draws: Vec<(usize, NodeDraw)>,
}

impl Lowering<'_> {
    fn color(&self, spec: Option<&ColorSpec>, fallback: [f32; 4]) -> Result<[f32; 4], String> {
        spec.map_or(Ok(fallback), |c| c.resolve(self.theme, self.data))
    }

    fn push(&mut self, depth: usize, draw: NodeDraw) -> String {
        self.draws.push((depth, draw));
        format!("n{}", self.draws.len() - 1)
    }

    fn lower(&mut self, node: &TemplateNode, depth: usize) -> Result<Option<LayoutNode>, String> {
        self.budget.enter(depth)?;
        let theme_px = self.theme.font_px;
        match node {
            TemplateNode::Box {
                flow,
                align,
                width,
                height,
                padding,
                gap,
                bg,
                border,
                border_width,
                radius,
                hit_id,
                visible_if,
                children,
                ..
            } => {
                if !eval_guard(visible_if.as_deref(), self.data)? {
                    return Ok(None);
                }
                let bg = bg
                    .as_ref()
                    .map(|c| c.resolve(self.theme, self.data))
                    .transpose()?;
                let border = border
                    .as_ref()
                    .map(|c| c.resolve(self.theme, self.data))
                    .transpose()?;
                let id = self.push(
                    depth,
                    NodeDraw::Box {
                        bg,
                        border,
                        border_width: clean_non_neg(*border_width),
                        radius: clean_non_neg(*radius),
                        hit_id: hit_id.clone(),
                    },
                );
                let mut kids = Vec::with_capacity(children.len());
                for child in children {
                    if let Some(k) = self.lower(child, depth + 1)? {
                        kids.push(k);
                    }
                }
                Ok(Some(
                    LayoutNode::new(id)
                        .with_walk(Walk {
                            width: *width,
                            height: *height,
                            ..Walk::fit()
                        })
                        .with_flow(*flow)
                        .with_align(*align)
                        .with_padding(*padding)
                        .with_gap(*gap)
                        .with_children(kids),
                ))
            }
            TemplateNode::Text {
                text,
                color,
                font_px,
                align_right,
                max_width,
                visible_if,
                ..
            } => {
                if !eval_guard(visible_if.as_deref(), self.data)? {
                    return Ok(None);
                }
                let text = interpolate_template_str(text, self.data)?;
                let color = self.color(color.as_ref(), self.theme.text_primary.0)?;
                let raw_px = font_px.unwrap_or(theme_px);
                let font_px = if raw_px.is_finite() {
                    raw_px.clamp(MIN_PLUGIN_FONT_PX, MAX_PLUGIN_FONT_PX)
                } else {
                    theme_px.clamp(MIN_PLUGIN_FONT_PX, MAX_PLUGIN_FONT_PX)
                };
                let max_width = max_width.map(clean_non_neg);
                let text_w = self.theme.text_width(&text, font_px);
                let mut walk = Walk::fit();
                walk.max_width = max_width;
                if *align_right {
                    // Right-aligned text claims the free main/cross extent so it can hug the end.
                    walk.width = Size::Fill { weight: 1.0 };
                }
                let id = self.push(
                    depth,
                    NodeDraw::Text {
                        text,
                        color,
                        font_px,
                        align_right: *align_right,
                        max_width,
                    },
                );
                Ok(Some(LayoutNode::new(id).with_walk(walk).with_intrinsic(
                    text_w,
                    clean_non_neg(font_px) * TEXT_LINE_HEIGHT,
                )))
            }
            TemplateNode::Bar {
                value,
                max,
                width,
                height,
                fill,
                track,
                radius,
                label,
                visible_if,
                ..
            } => {
                if !eval_guard(visible_if.as_deref(), self.data)? {
                    return Ok(None);
                }
                let v = ProbeExpr::parse(value)?.eval(self.data)?.as_f64();
                let m = ProbeExpr::parse(max)?.eval(self.data)?.as_f64();
                let ratio = match (v, m) {
                    (Some(v), Some(m)) if m > 0.0 => {
                        let r = v / m;
                        if r.is_finite() {
                            r.clamp(0.0, 1.0) as f32
                        } else {
                            0.0
                        }
                    }
                    _ => 0.0,
                };
                let bar_size = (
                    clean_non_neg(width.unwrap_or(DEFAULT_BAR_SIZE.0)),
                    clean_non_neg(height.unwrap_or(DEFAULT_BAR_SIZE.1)),
                );
                let fill = self.color(fill.as_ref(), self.theme.accent.0)?;
                let track = self.color(track.as_ref(), self.theme.bg_raised.0)?;
                let label = label
                    .as_ref()
                    .map(|l| interpolate_template_str(l, self.data))
                    .transpose()?;
                let (mut w, mut h) = bar_size;
                if let Some(l) = &label {
                    w += BAR_LABEL_GAP + self.theme.text_width(l, theme_px);
                    h = h.max(clean_non_neg(theme_px) * TEXT_LINE_HEIGHT);
                }
                let id = self.push(
                    depth,
                    NodeDraw::Bar {
                        ratio,
                        bar_size,
                        fill,
                        track,
                        radius: radius.map(clean_non_neg),
                        label,
                        font_px: theme_px,
                        color: self.theme.text_muted.0,
                    },
                );
                Ok(Some(LayoutNode::new(id).with_walk(Walk::fixed(w, h))))
            }
            TemplateNode::Spacer { width, height } => {
                let id = self.push(depth, NodeDraw::Spacer);
                Ok(Some(LayoutNode::new(id).with_walk(Walk {
                    width: *width,
                    height: *height,
                    ..Walk::fit()
                })))
            }
        }
    }
}

/// Clip `rect` into `[0..w, 0..h]`; `None` when empty or non-finite.
fn clip_rect(rect: [f32; 4], w: f32, h: f32) -> Option<[f32; 4]> {
    if rect.iter().any(|v| !v.is_finite()) {
        return None;
    }
    let x0 = rect[0].clamp(0.0, w);
    let y0 = rect[1].clamp(0.0, h);
    let x1 = (rect[0] + rect[2].max(0.0)).clamp(0.0, w);
    let y1 = (rect[1] + rect[3].max(0.0)).clamp(0.0, h);
    (x1 > x0 && y1 > y0).then_some([x0, y0, x1 - x0, y1 - y0])
}

/// Radius clamped to half the rectangle's shorter side.
fn fit_radius(radius: f32, rect: [f32; 4]) -> f32 {
    clean_non_neg(radius).min(rect[2] * 0.5).min(rect[3] * 0.5)
}

/// Visual paint parameters for one template rectangle primitive.
#[derive(Clone, Copy)]
struct RectPaint {
    fill: [f32; 4],
    border: [f32; 4],
    border_width: f32,
    radius: f32,
    z: f32,
}

/// Visual paint parameters for one template text run.
#[derive(Clone, Copy)]
struct TextPaint {
    color: [f32; 4],
    font_px: f32,
    max_width: Option<f32>,
    z: f32,
}

/// Owns the output [`UiDrawList`] while emitting clipped rectangles, text runs, and hit boxes
/// for a solved [`UiTemplate`] card.
struct TemplatePainter<'a> {
    dl: UiDrawList,
    theme: &'a ThemeTokens,
}

impl<'a> TemplatePainter<'a> {
    fn new(w: f32, h: f32, theme: &'a ThemeTokens) -> Self {
        Self {
            dl: UiDrawList::new(w, h),
            theme,
        }
    }

    fn push_rect(&mut self, rect: [f32; 4], style: RectPaint) {
        let (w, h) = self.dl.size;
        if let Some(r) = clip_rect(rect, w, h) {
            self.dl.rects.push(UiRect {
                rect: r,
                fill: style.fill,
                border: style.border,
                border_width: clean_non_neg(style.border_width)
                    .min(r[2] * 0.5)
                    .min(r[3] * 0.5),
                radius: fit_radius(style.radius, r),
                corners: 0,
                z: style.z,
            });
        }
    }

    fn push_text(&mut self, pos: [f32; 2], text: String, style: TextPaint) {
        let (w, h) = self.dl.size;
        if text.is_empty()
            || !pos[0].is_finite()
            || !pos[1].is_finite()
            || pos[0] >= w
            || pos[1] >= h
        {
            return;
        }
        let room = (w - pos[0]).max(0.0);
        self.dl.texts.push(UiText {
            pos,
            text,
            color: style.color,
            font_px: style.font_px,
            max_width: Some(style.max_width.map_or(room, |m| m.min(room))),
            z: style.z,
        });
    }

    fn paint_title(
        &mut self,
        title: String,
        solved: &[SolvedRect],
        spacing: f32,
        theme: &ThemeTokens,
    ) {
        let (w, h) = self.dl.size;
        self.push_rect(
            [0.0, 0.0, w, h],
            RectPaint {
                fill: theme.bg_panel.0,
                border: theme.border_subtle.0,
                border_width: theme.border_width,
                radius: theme.radius_md,
                z: 0.0,
            },
        );
        if let Some(r) = find_rect(solved, "title") {
            let y = r[1] + (r[3] - theme.font_px).max(0.0) * 0.5;
            let max_title_w = r[2].min((w - r[0] - spacing).max(0.0));
            self.push_text(
                [r[0], y],
                title,
                TextPaint {
                    color: theme.text_primary.0,
                    font_px: theme.font_px,
                    max_width: Some(max_title_w),
                    z: 1.0,
                },
            );
        }
        if let Some(r) = find_rect(solved, "divider") {
            self.push_rect(
                r,
                RectPaint {
                    fill: theme.border_subtle.0,
                    border: [0.0; 4],
                    border_width: 0.0,
                    radius: 0.0,
                    z: 0.5,
                },
            );
        }
    }

    fn paint_node(&mut self, rect: [f32; 4], z: f32, draw: &mut NodeDraw) {
        let transparent = [0.0; 4];
        let (w, h) = self.dl.size;
        match draw {
            NodeDraw::Box {
                bg,
                border,
                border_width,
                radius,
                hit_id,
            } => {
                if bg.is_some() || border.is_some() {
                    self.push_rect(
                        rect,
                        RectPaint {
                            fill: bg.unwrap_or(transparent),
                            border: border.unwrap_or(transparent),
                            border_width: if border.is_some() { *border_width } else { 0.0 },
                            radius: *radius,
                            z,
                        },
                    );
                }
                if let Some(id) = hit_id.take() {
                    if let Some(hr) = clip_rect(rect, w, h) {
                        self.dl.hit_boxes.push(UiHitBox { id, rect: hr });
                    }
                }
            }
            NodeDraw::Text {
                text,
                color,
                font_px,
                align_right,
                max_width,
            } => {
                let text_w = self.theme.text_width(text, *font_px);
                let x = if *align_right {
                    rect[0] + (rect[2] - text_w).max(0.0)
                } else {
                    rect[0]
                };
                let y = rect[1] + (rect[3] - *font_px).max(0.0) * 0.5;
                let room = (rect[0] + rect[2] - x).max(0.0);
                let mw = max_width.map_or(room, |m| m.min(room));
                self.push_text(
                    [x, y],
                    std::mem::take(text),
                    TextPaint {
                        color: *color,
                        font_px: *font_px,
                        max_width: Some(mw),
                        z: z + 0.5,
                    },
                );
            }
            NodeDraw::Bar {
                ratio,
                bar_size,
                fill,
                track,
                radius,
                label,
                font_px,
                color,
            } => {
                let bw = bar_size.0.min(rect[2]);
                let bh = bar_size.1.min(rect[3]);
                let ty = rect[1] + (rect[3] - bh) * 0.5;
                let rad = radius.unwrap_or(bh * 0.5);
                self.push_rect(
                    [rect[0], ty, bw, bh],
                    RectPaint {
                        fill: *track,
                        border: transparent,
                        border_width: 0.0,
                        radius: rad,
                        z,
                    },
                );
                let fw = bw * *ratio;
                if fw > 0.0 {
                    self.push_rect(
                        [rect[0], ty, fw, bh],
                        RectPaint {
                            fill: *fill,
                            border: transparent,
                            border_width: 0.0,
                            radius: rad,
                            z: z + 0.25,
                        },
                    );
                }
                if let Some(l) = label.take() {
                    let x = rect[0] + bw + BAR_LABEL_GAP;
                    let room = (rect[0] + rect[2] - x).max(0.0);
                    if room > 0.0 {
                        let y = rect[1] + (rect[3] - *font_px).max(0.0) * 0.5;
                        self.push_text(
                            [x, y],
                            l,
                            TextPaint {
                                color: *color,
                                font_px: *font_px,
                                max_width: Some(room),
                                z: z + 0.5,
                            },
                        );
                    }
                }
            }
            NodeDraw::Spacer => {}
        }
    }

    fn finish(self) -> UiDrawList {
        self.dl
    }
}

impl UiTemplate {
    /// Render the template against live `data` (typically Stage's `Inspect` JSON) into a placed
    /// screen rectangle `[x, y, w, h]` and surface-local [`UiDrawList`].
    ///
    /// Returns `Ok(None)` when `visible_if` evaluates to false or the output has zero area.
    /// Node count and depth are re-checked here, so an unvalidated template still cannot stall
    /// or panic; expression errors (e.g. the step cap) surface as `Err`.
    pub fn render(
        &self,
        data: &serde_json::Value,
        output_size: (f32, f32),
        theme: &ThemeTokens,
    ) -> Result<Option<([f32; 4], UiDrawList)>, String> {
        let (out_w, out_h) = output_size;
        if !(out_w.is_finite() && out_h.is_finite() && out_w > 0.0 && out_h > 0.0) {
            return Ok(None);
        }
        if !eval_guard(self.visible_if.as_deref(), data)? {
            return Ok(None);
        }
        let avail = (
            out_w.min(MAX_PLUGIN_CANVAS_PX),
            out_h.min(MAX_PLUGIN_CANVAS_PX),
        );

        let mut lowering = Lowering {
            data,
            theme,
            budget: NodeBudget::default(),
            draws: Vec::new(),
        };
        let root = lowering.lower(&self.root, 1)?;

        let title = self
            .title
            .as_ref()
            .map(|t| interpolate_template_str(t, data))
            .transpose()?;
        let spacing = clean_non_neg(theme.spacing);
        let mut card = LayoutNode::new("card")
            .with_walk(Walk {
                width: self.width,
                height: self.height,
                max_width: self.max_width,
                max_height: self.max_height,
                ..Walk::fit()
            })
            .with_flow(Flow::Column);
        if let Some(t) = &title {
            card = card
                .with_padding(Edges::all(spacing))
                .with_gap(spacing * 0.5)
                .with_child(
                    LayoutNode::new("title")
                        .with_walk(Walk {
                            width: Size::Fill { weight: 1.0 },
                            ..Walk::fit()
                        })
                        .with_intrinsic(
                            theme.text_width(t, theme.font_px),
                            clean_non_neg(theme.font_px) * TEXT_LINE_HEIGHT,
                        ),
                )
                .with_child(LayoutNode::new("divider").with_walk(Walk {
                    width: Size::Fill { weight: 1.0 },
                    height: Size::Fixed(1.0),
                    ..Walk::fit()
                }));
        }
        if let Some(root) = root {
            card = card.with_child(root);
        }

        let solved = solve_layout(&card, avail);
        let card_rect = find_rect(&solved, "card").unwrap_or([0.0; 4]);
        let w = clean_non_neg(card_rect[2]).min(avail.0);
        let h = clean_non_neg(card_rect[3]).min(avail.1);
        if w <= 0.0 || h <= 0.0 {
            return Ok(None);
        }

        let mut painter = TemplatePainter::new(w, h, theme);
        if let Some(t) = title {
            painter.paint_title(t, &solved, spacing, theme);
        }

        let mut paint_seq: usize = 0;
        for s in &solved {
            let Some(idx) = s.id.strip_prefix('n').and_then(|n| n.parse::<usize>().ok()) else {
                continue;
            };
            let Some((_depth, draw)) = lowering.draws.get_mut(idx) else {
                continue;
            };
            // Monotonic pre-order paint sequence keeps visual stacking aligned with
            // `UiDrawList::hit_test` reverse-order lookup even under `Flow::Overlay`.
            paint_seq += 1;
            let z = 1.0 + paint_seq as f32;
            painter.paint_node(s.rect, z, draw);
        }

        let dl = painter.finish();
        let x = anchor_axis(self.anchor, true, out_w, w, self.offset[0]);
        let y = anchor_axis(self.anchor, false, out_h, h, self.offset[1]);
        validate_draw_list(&dl)?;
        Ok(Some(([x, y, w, h], dl)))
    }
}

/// Place a card of extent `size` along one axis of an output of extent `out`, clamped inside.
fn anchor_axis(anchor: TemplateAnchor, horizontal: bool, out: f32, size: f32, offset: f32) -> f32 {
    let slack = (out - size).max(0.0);
    let offset = if offset.is_finite() { offset } else { 0.0 };
    let far = match anchor {
        TemplateAnchor::TopLeft => false,
        TemplateAnchor::TopRight => horizontal,
        TemplateAnchor::BottomLeft => !horizontal,
        TemplateAnchor::BottomRight => true,
        TemplateAnchor::Center => return (slack * 0.5 + offset).clamp(0.0, slack),
    };
    let pos = if far { slack - offset } else { offset };
    pos.clamp(0.0, slack)
}
