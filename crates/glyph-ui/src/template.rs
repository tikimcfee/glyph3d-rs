//! Zero-dependency declarative [`UiTemplate`] HUD cards and step-bounded [`ProbeExpr`] /
//! [`ProbeRule`] live telemetry alert engine (Stage Tier 3a).
//!
//! Designed for sub-millisecond live authoring over `ControlPort` / `stagectl` without invoking
//! a compiler: all expressions and templates are strictly bounded in length, nesting depth, node
//! count, and evaluation steps so malformed input can never panic or stall a 120 Hz render loop.

use serde::{Deserialize, Serialize};

use crate::draw::{UiDrawList, UiHitBox, UiRect, UiText};
use crate::layout::{
    clean_non_neg, find_rect, solve_layout, Align, Edges, Flow, LayoutNode, Size, Walk,
};
use crate::plugin_wire::{
    validate_draw_list, MAX_PLUGIN_CANVAS_PX, MAX_PLUGIN_FONT_PX, MIN_PLUGIN_FONT_PX,
};
use crate::theme::{Color, ThemeTokens};

/// Maximum byte length of a template or probe identifier.
pub const MAX_TEMPLATE_ID_LEN: usize = 64;
/// Maximum byte length of a template box `hit_id` (allows `:` for e.g. `close_template:<id>`).
pub const MAX_HIT_ID_LEN: usize = 128;
/// Maximum byte length of a single probe expression string.
pub const MAX_EXPR_LEN: usize = 1024;
/// Maximum AST nesting depth of a probe expression.
pub const MAX_EXPR_DEPTH: usize = 24;
/// Maximum evaluation steps permitted per expression evaluation.
pub const MAX_EXPR_STEPS: usize = 256;
/// Maximum string byte length produced by any [`ProbeExpr`] value, concatenation, or `fmt()`.
pub const MAX_EXPR_STRING_BYTES: usize = 4_096;
/// Maximum raw byte length of one template string passed to [`validate_template_str`] /
/// [`interpolate_template_str`].
pub const MAX_TEMPLATE_STR_BYTES: usize = 4_096;
/// Maximum interpolated output byte length produced by [`interpolate_template_str`].
pub const MAX_INTERP_OUTPUT_BYTES: usize = 4_096;
/// Maximum number of [`TemplateNode`]s in one [`UiTemplate`].
pub const MAX_TEMPLATE_NODES: usize = 256;
/// Maximum nesting depth of a [`UiTemplate`] node tree.
pub const MAX_TEMPLATE_DEPTH: usize = 24;
/// Maximum `{{expr}}` interpolation segments allowed in one template string.
pub const MAX_INTERP_SEGMENTS: usize = 32;

/// Screen anchor for a declarative [`UiTemplate`] HUD overlay card.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TemplateAnchor {
    #[default]
    TopLeft,
    TopRight,
    BottomLeft,
    BottomRight,
    Center,
}

/// Color reference accepting either a `$theme.<token>` name / `#rrggbb[aa]` hex string or raw RGBA.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum ColorRef {
    Spec(String),
    Rgba([f32; 4]),
}

impl ColorRef {
    /// Validate syntax and finite components without needing a live theme.
    pub fn validate(&self) -> Result<(), String> {
        let _ = self.resolve(&ThemeTokens::default())?;
        Ok(())
    }

    /// Resolve this reference into linear/sRGB `[r, g, b, a]` against `theme`.
    pub fn resolve(&self, theme: &ThemeTokens) -> Result<[f32; 4], String> {
        match self {
            Self::Rgba(c) => {
                if c.iter().all(|v| v.is_finite() && *v >= 0.0 && *v <= 1.0) {
                    Ok(*c)
                } else {
                    Err(format!("color RGBA out of finite 0..=1 range: {c:?}"))
                }
            }
            Self::Spec(raw) => {
                let s = raw.trim();
                if let Some(tok) = s.strip_prefix("$theme.") {
                    match tok {
                        "bg_bar" => Ok(theme.bg_bar.0),
                        "bg_panel" | "bg" | "surface" => Ok(theme.bg_panel.0),
                        "bg_raised" | "surface_alt" => Ok(theme.bg_raised.0),
                        "bg_selected" => Ok(theme.bg_selected.0),
                        "bg_scrim" => Ok(theme.bg_scrim.0),
                        "border_subtle" | "border" => Ok(theme.border_subtle.0),
                        "border_focused" | "border_focus" => Ok(theme.border_focused.0),
                        "border_urgent" | "urgent" => Ok(theme.border_urgent.0),
                        "text_primary" | "text" => Ok(theme.text_primary.0),
                        "text_muted" => Ok(theme.text_muted.0),
                        "accent" => Ok(theme.accent.0),
                        "ok" => Ok([0.28, 0.84, 0.48, 1.0]),
                        "warn" => Ok([0.98, 0.72, 0.28, 1.0]),
                        other => Err(format!("unknown $theme token '{other}'")),
                    }
                } else {
                    Color::parse_hex(s).map(|c| c.0)
                }
            }
        }
    }
}

/// Solid or expression-conditioned color specification on a [`TemplateNode`].
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum ColorSpec {
    Conditional {
        #[serde(rename = "if")]
        condition: String,
        then: ColorRef,
        #[serde(rename = "else")]
        otherwise: ColorRef,
    },
    Solid(ColorRef),
}

fn default_template_offset() -> [f32; 2] {
    [12.0, 40.0]
}

/// Declarative node tree for a live [`UiTemplate`] HUD card.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum TemplateNode {
    Box {
        #[serde(default)]
        id: String,
        #[serde(default)]
        flow: Flow,
        #[serde(default)]
        align: Align,
        #[serde(default)]
        width: Size,
        #[serde(default)]
        height: Size,
        #[serde(default)]
        padding: Edges,
        #[serde(default)]
        gap: f32,
        #[serde(default)]
        bg: Option<ColorSpec>,
        #[serde(default)]
        border: Option<ColorSpec>,
        #[serde(default)]
        border_width: f32,
        #[serde(default)]
        radius: f32,
        #[serde(default)]
        hit_id: Option<String>,
        #[serde(default)]
        visible_if: Option<String>,
        #[serde(default)]
        children: Vec<TemplateNode>,
    },
    Text {
        #[serde(default)]
        id: String,
        text: String,
        #[serde(default)]
        color: Option<ColorSpec>,
        #[serde(default)]
        font_px: Option<f32>,
        #[serde(default)]
        align_right: bool,
        #[serde(default)]
        max_width: Option<f32>,
        #[serde(default)]
        visible_if: Option<String>,
    },
    Bar {
        #[serde(default)]
        id: String,
        value: String,
        max: String,
        #[serde(default)]
        width: Option<f32>,
        #[serde(default)]
        height: Option<f32>,
        #[serde(default)]
        fill: Option<ColorSpec>,
        #[serde(default)]
        track: Option<ColorSpec>,
        #[serde(default)]
        radius: Option<f32>,
        #[serde(default)]
        label: Option<String>,
        #[serde(default)]
        visible_if: Option<String>,
    },
    Spacer {
        #[serde(default)]
        width: Size,
        #[serde(default)]
        height: Size,
    },
}

/// Top-level live declarative HUD overlay card pushed via `ControlCommand::UpsertTemplate`.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct UiTemplate {
    pub id: String,
    #[serde(default)]
    pub title: Option<String>,
    #[serde(default)]
    pub anchor: TemplateAnchor,
    #[serde(default = "default_template_offset")]
    pub offset: [f32; 2],
    #[serde(default)]
    pub width: Size,
    #[serde(default)]
    pub height: Size,
    #[serde(default)]
    pub max_width: Option<f32>,
    #[serde(default)]
    pub max_height: Option<f32>,
    #[serde(default)]
    pub visible_if: Option<String>,
    pub root: TemplateNode,
}

impl ColorSpec {
    /// Validate the conditional expression (if any) and every embedded [`ColorRef`].
    pub fn validate(&self) -> Result<(), String> {
        match self {
            Self::Solid(c) => c.validate(),
            Self::Conditional {
                condition,
                then,
                otherwise,
            } => {
                ProbeExpr::parse(condition)?;
                then.validate()?;
                otherwise.validate()
            }
        }
    }

    /// Resolve against `theme`, evaluating a conditional `if` expression against `data`.
    pub fn resolve(
        &self,
        theme: &ThemeTokens,
        data: &serde_json::Value,
    ) -> Result<[f32; 4], String> {
        match self {
            Self::Solid(c) => c.resolve(theme),
            Self::Conditional {
                condition,
                then,
                otherwise,
            } => {
                if ProbeExpr::parse(condition)?.eval_bool(data)? {
                    then.resolve(theme)
                } else {
                    otherwise.resolve(theme)
                }
            }
        }
    }
}

/// Line-height factor applied to `font_px` when sizing text rows.
const TEXT_LINE_HEIGHT: f32 = 1.3;
/// Approximate advance per character as a fraction of `font_px` (monospace-ish estimate).
const TEXT_ADVANCE: f32 = 0.6;
/// Default [`TemplateNode::Bar`] track width and height (px).
const DEFAULT_BAR_SIZE: (f32, f32) = (120.0, 8.0);
/// Gap between a bar track and its label (px).
const BAR_LABEL_GAP: f32 = 6.0;

fn approx_text_width(text: &str, font_px: f32) -> f32 {
    text.chars().count() as f32 * clean_non_neg(font_px) * TEXT_ADVANCE
}

fn check_non_neg(what: &str, v: f32) -> Result<(), String> {
    if v.is_finite() && v >= 0.0 {
        Ok(())
    } else {
        Err(format!("{what} must be finite and non-negative, got {v}"))
    }
}

fn check_size(what: &str, s: Size) -> Result<(), String> {
    match s {
        Size::Fit => Ok(()),
        Size::Fixed(v) | Size::Rel(v) | Size::Fill { weight: v } => check_non_neg(what, v),
    }
}

fn check_edges(what: &str, e: &Edges) -> Result<(), String> {
    for v in [e.top, e.right, e.bottom, e.left] {
        check_non_neg(what, v)?;
    }
    Ok(())
}

fn check_expr(what: &str, src: &str) -> Result<(), String> {
    ProbeExpr::parse(src)
        .map(|_| ())
        .map_err(|e| format!("{what}: {e}"))
}

fn check_color(what: &str, c: Option<&ColorSpec>) -> Result<(), String> {
    c.map_or(Ok(()), |c| c.validate().map_err(|e| format!("{what}: {e}")))
}

fn eval_guard(guard: Option<&str>, data: &serde_json::Value) -> Result<bool, String> {
    match guard {
        None => Ok(true),
        Some(src) => ProbeExpr::parse(src)?.eval_bool(data),
    }
}

/// Count and depth budget shared by [`UiTemplate::validate`] and [`UiTemplate::render`].
#[derive(Default)]
struct NodeBudget {
    count: usize,
}

impl NodeBudget {
    fn enter(&mut self, depth: usize) -> Result<(), String> {
        if depth > MAX_TEMPLATE_DEPTH {
            return Err(format!(
                "template nesting depth {depth} exceeds cap {MAX_TEMPLATE_DEPTH}"
            ));
        }
        self.count += 1;
        if self.count > MAX_TEMPLATE_NODES {
            return Err(format!(
                "template node count exceeds cap {MAX_TEMPLATE_NODES}"
            ));
        }
        Ok(())
    }
}

fn validate_node(node: &TemplateNode, depth: usize, budget: &mut NodeBudget) -> Result<(), String> {
    budget.enter(depth)?;
    match node {
        TemplateNode::Box {
            id,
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
            if !id.is_empty() {
                validate_identifier(id)?;
            }
            check_size("box width", *width)?;
            check_size("box height", *height)?;
            check_edges("box padding", padding)?;
            check_non_neg("box gap", *gap)?;
            check_non_neg("box border_width", *border_width)?;
            check_non_neg("box radius", *radius)?;
            check_color("box bg", bg.as_ref())?;
            check_color("box border", border.as_ref())?;
            if let Some(hit) = hit_id {
                validate_hit_id(hit).map_err(|e| format!("box hit_id: {e}"))?;
            }
            if let Some(v) = visible_if {
                check_expr("box visible_if", v)?;
            }
            for child in children {
                validate_node(child, depth + 1, budget)?;
            }
        }
        TemplateNode::Text {
            id,
            text,
            color,
            font_px,
            max_width,
            visible_if,
            ..
        } => {
            if !id.is_empty() {
                validate_identifier(id)?;
            }
            validate_template_str(text).map_err(|e| format!("text: {e}"))?;
            check_color("text color", color.as_ref())?;
            if let Some(px) = font_px {
                if !(px.is_finite() && *px >= MIN_PLUGIN_FONT_PX && *px <= MAX_PLUGIN_FONT_PX) {
                    return Err(format!(
                        "text font_px must be in {MIN_PLUGIN_FONT_PX}..={MAX_PLUGIN_FONT_PX}, got {px}"
                    ));
                }
            }
            if let Some(mw) = max_width {
                check_non_neg("text max_width", *mw)?;
            }
            if let Some(v) = visible_if {
                check_expr("text visible_if", v)?;
            }
        }
        TemplateNode::Bar {
            id,
            value,
            max,
            width,
            height,
            fill,
            track,
            radius,
            label,
            visible_if,
        } => {
            if !id.is_empty() {
                validate_identifier(id)?;
            }
            check_expr("bar value", value)?;
            check_expr("bar max", max)?;
            for (what, v) in [
                ("bar width", width),
                ("bar height", height),
                ("bar radius", radius),
            ] {
                if let Some(v) = v {
                    check_non_neg(what, *v)?;
                }
            }
            check_color("bar fill", fill.as_ref())?;
            check_color("bar track", track.as_ref())?;
            if let Some(l) = label {
                validate_template_str(l).map_err(|e| format!("bar label: {e}"))?;
            }
            if let Some(v) = visible_if {
                check_expr("bar visible_if", v)?;
            }
        }
        TemplateNode::Spacer { width, height } => {
            check_size("spacer width", *width)?;
            check_size("spacer height", *height)?;
        }
    }
    Ok(())
}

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
                let text_w = approx_text_width(&text, font_px);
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
                    w += BAR_LABEL_GAP + approx_text_width(l, theme_px);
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

fn push_rect(
    dl: &mut UiDrawList,
    rect: [f32; 4],
    fill: [f32; 4],
    border: [f32; 4],
    border_width: f32,
    radius: f32,
    z: f32,
) {
    let (w, h) = dl.size;
    if let Some(r) = clip_rect(rect, w, h) {
        dl.rects.push(UiRect {
            rect: r,
            fill,
            border,
            border_width: clean_non_neg(border_width).min(r[2] * 0.5).min(r[3] * 0.5),
            radius: fit_radius(radius, r),
            corners: 0,
            z,
        });
    }
}

fn push_text(
    dl: &mut UiDrawList,
    pos: [f32; 2],
    text: String,
    color: [f32; 4],
    font_px: f32,
    max_width: Option<f32>,
    z: f32,
) {
    let (w, h) = dl.size;
    if text.is_empty() || !pos[0].is_finite() || !pos[1].is_finite() || pos[0] >= w || pos[1] >= h {
        return;
    }
    let room = (w - pos[0]).max(0.0);
    dl.texts.push(UiText {
        pos,
        text,
        color,
        font_px,
        max_width: Some(max_width.map_or(room, |m| m.min(room))),
        z,
    });
}

impl UiTemplate {
    /// Validate identifier, bounds, color specs, and all embedded expressions up front, so a bad
    /// template fails at `UpsertTemplate` registration rather than at render time.
    pub fn validate(&self) -> Result<(), String> {
        validate_identifier(&self.id)?;
        if !self.offset.iter().all(|v| v.is_finite()) {
            return Err(format!(
                "template offset must be finite, got {:?}",
                self.offset
            ));
        }
        check_size("template width", self.width)?;
        check_size("template height", self.height)?;
        if let Some(v) = self.max_width {
            check_non_neg("template max_width", v)?;
        }
        if let Some(v) = self.max_height {
            check_non_neg("template max_height", v)?;
        }
        if let Some(v) = &self.visible_if {
            check_expr("template visible_if", v)?;
        }
        if let Some(t) = &self.title {
            validate_template_str(t).map_err(|e| format!("template title: {e}"))?;
        }
        validate_node(&self.root, 1, &mut NodeBudget::default())
    }

    /// Evaluate the template's top-level `visible_if` guard against `data` (`true` when unset;
    /// `false` when the guard fails to parse or evaluate, so broken guards stay hidden).
    #[must_use]
    pub fn is_visible(&self, data: &serde_json::Value) -> bool {
        eval_guard(self.visible_if.as_deref(), data).unwrap_or(false)
    }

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
                            approx_text_width(t, theme.font_px),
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

        let mut dl = UiDrawList::new(w, h);
        if let Some(t) = title {
            push_rect(
                &mut dl,
                [0.0, 0.0, w, h],
                theme.bg_panel.0,
                theme.border_subtle.0,
                theme.border_width,
                theme.radius_md,
                0.0,
            );
            if let Some(r) = find_rect(&solved, "title") {
                let y = r[1] + (r[3] - theme.font_px).max(0.0) * 0.5;
                let max_title_w = r[2].min((w - r[0] - spacing).max(0.0));
                push_text(
                    &mut dl,
                    [r[0], y],
                    t,
                    theme.text_primary.0,
                    theme.font_px,
                    Some(max_title_w),
                    1.0,
                );
            }
            if let Some(r) = find_rect(&solved, "divider") {
                push_rect(&mut dl, r, theme.border_subtle.0, [0.0; 4], 0.0, 0.0, 0.5);
            }
        }

        let transparent = [0.0; 4];
        let mut paint_seq: usize = 0;
        for s in &solved {
            let Some(idx) = s.id.strip_prefix('n').and_then(|n| n.parse::<usize>().ok()) else {
                continue;
            };
            let Some((_depth, draw)) = lowering.draws.get_mut(idx) else {
                continue;
            };
            let r = s.rect;
            // Monotonic pre-order paint sequence keeps visual stacking aligned with
            // `UiDrawList::hit_test` reverse-order lookup even under `Flow::Overlay`.
            paint_seq += 1;
            let z = 1.0 + paint_seq as f32;
            match draw {
                NodeDraw::Box {
                    bg,
                    border,
                    border_width,
                    radius,
                    hit_id,
                } => {
                    if bg.is_some() || border.is_some() {
                        push_rect(
                            &mut dl,
                            r,
                            bg.unwrap_or(transparent),
                            border.unwrap_or(transparent),
                            if border.is_some() { *border_width } else { 0.0 },
                            *radius,
                            z,
                        );
                    }
                    if let Some(id) = hit_id.take() {
                        if let Some(hr) = clip_rect(r, w, h) {
                            dl.hit_boxes.push(UiHitBox { id, rect: hr });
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
                    let text_w = approx_text_width(text, *font_px);
                    let x = if *align_right {
                        r[0] + (r[2] - text_w).max(0.0)
                    } else {
                        r[0]
                    };
                    let y = r[1] + (r[3] - *font_px).max(0.0) * 0.5;
                    let room = (r[0] + r[2] - x).max(0.0);
                    let mw = max_width.map_or(room, |m| m.min(room));
                    push_text(
                        &mut dl,
                        [x, y],
                        std::mem::take(text),
                        *color,
                        *font_px,
                        Some(mw),
                        z + 0.5,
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
                    let bw = bar_size.0.min(r[2]);
                    let bh = bar_size.1.min(r[3]);
                    let ty = r[1] + (r[3] - bh) * 0.5;
                    let rad = radius.unwrap_or(bh * 0.5);
                    push_rect(
                        &mut dl,
                        [r[0], ty, bw, bh],
                        *track,
                        transparent,
                        0.0,
                        rad,
                        z,
                    );
                    let fw = bw * *ratio;
                    if fw > 0.0 {
                        push_rect(
                            &mut dl,
                            [r[0], ty, fw, bh],
                            *fill,
                            transparent,
                            0.0,
                            rad,
                            z + 0.25,
                        );
                    }
                    if let Some(l) = label.take() {
                        let x = r[0] + bw + BAR_LABEL_GAP;
                        let room = (r[0] + r[2] - x).max(0.0);
                        if room > 0.0 {
                            let y = r[1] + (r[3] - *font_px).max(0.0) * 0.5;
                            push_text(&mut dl, [x, y], l, *color, *font_px, Some(room), z + 0.5);
                        }
                    }
                }
                NodeDraw::Spacer => {}
            }
        }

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

/// Runtime value produced by [`ProbeExpr::eval`].
#[derive(Clone, Debug, PartialEq)]
pub enum ProbeValue {
    Null,
    Bool(bool),
    Number(f64),
    Str(String),
}

impl ProbeValue {
    /// JavaScript/JQ-style truthiness for boolean predicates (`false`, `null`, `0`, `""` are false).
    #[must_use]
    pub fn is_truthy(&self) -> bool {
        match self {
            Self::Null => false,
            Self::Bool(b) => *b,
            Self::Number(n) => n.is_finite() && *n != 0.0,
            Self::Str(s) => !s.is_empty(),
        }
    }

    /// Extract a finite floating-point number when available.
    #[must_use]
    pub fn as_f64(&self) -> Option<f64> {
        match self {
            Self::Number(n) if n.is_finite() => Some(*n),
            _ => None,
        }
    }

    /// Format this value for `{{expr}}` display interpolation.
    #[must_use]
    pub fn to_display_string(&self) -> String {
        match self {
            Self::Null => "-".to_owned(),
            Self::Bool(b) => b.to_string(),
            Self::Number(n) => {
                if n.fract() == 0.0 && n.abs() < 1e15 {
                    format!("{:.0}", n)
                } else {
                    format!("{n}")
                }
            }
            Self::Str(s) => s.clone(),
        }
    }
}

// ---------------------------------------------------------------------------------------------
// Expression language
// ---------------------------------------------------------------------------------------------
//
// Precedence, loosest first (all binary operators left-associative):
//
//   ||   &&   == !=   < <= > >=   ??   + -   * /   unary ! -   primary
//
// `??` binds tighter than comparison (as in Swift), so `fps ?? 0 < 30` reads `(fps ?? 0) < 30`.
// Primaries: number / string / `true` / `false` / `null` literals, `( expr )`, builtin calls
// `name(args)`, and JSON paths `ident(.ident | [int] | ["key"])*` resolved against the data.

/// One JSON path step: `.key` / `["key"]` or `[index]`.
#[derive(Clone, Debug, PartialEq)]
enum Seg {
    Key(String),
    Index(usize),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum BinOp {
    Or,
    And,
    Eq,
    Ne,
    Lt,
    Le,
    Gt,
    Ge,
    Coalesce,
    Add,
    Sub,
    Mul,
    Div,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Func {
    Round,
    Fmt,
    Min,
    Max,
    Clamp,
    Abs,
    Len,
    Exists,
}

impl Func {
    fn lookup(name: &str) -> Option<(Self, &'static [usize])> {
        Some(match name {
            "round" => (Self::Round, &[1, 2]),
            "fmt" => (Self::Fmt, &[2]),
            "min" => (Self::Min, &[2]),
            "max" => (Self::Max, &[2]),
            "clamp" => (Self::Clamp, &[3]),
            "abs" => (Self::Abs, &[1]),
            "len" => (Self::Len, &[1]),
            "exists" => (Self::Exists, &[1]),
            _ => return None,
        })
    }
}

#[derive(Clone, Debug, PartialEq)]
enum Expr {
    Lit(ProbeValue),
    Path(Vec<Seg>),
    Not(Box<Expr>),
    Neg(Box<Expr>),
    Bin(BinOp, Box<Expr>, Box<Expr>),
    Call(Func, Vec<Expr>),
}

#[derive(Clone, Debug, PartialEq)]
enum Tok {
    Num(f64),
    Str(String),
    Ident(String),
    Sym(&'static str),
}

const SYMBOLS: [&str; 20] = [
    "==", "!=", "<=", ">=", "&&", "||", "??", "(", ")", "[", "]", ".", ",", "!", "-", "+", "*",
    "/", "<", ">",
];

fn lex(src: &str) -> Result<Vec<Tok>, String> {
    let bytes = src.as_bytes();
    let mut toks = Vec::new();
    let mut i = 0;
    while i < bytes.len() {
        let c = bytes[i];
        if c.is_ascii_whitespace() {
            i += 1;
        } else if c.is_ascii_digit() {
            let start = i;
            while i < bytes.len() && bytes[i].is_ascii_digit() {
                i += 1;
            }
            if i + 1 < bytes.len() && bytes[i] == b'.' && bytes[i + 1].is_ascii_digit() {
                i += 1;
                while i < bytes.len() && bytes[i].is_ascii_digit() {
                    i += 1;
                }
            }
            if i < bytes.len() && matches!(bytes[i], b'e' | b'E') {
                let mut j = i + 1;
                if j < bytes.len() && matches!(bytes[j], b'+' | b'-') {
                    j += 1;
                }
                if j < bytes.len() && bytes[j].is_ascii_digit() {
                    while j < bytes.len() && bytes[j].is_ascii_digit() {
                        j += 1;
                    }
                    i = j;
                }
            }
            let text = &src[start..i];
            let n: f64 = text
                .parse()
                .map_err(|_| format!("invalid number literal '{text}'"))?;
            if !n.is_finite() {
                return Err(format!("number literal '{text}' is not finite"));
            }
            toks.push(Tok::Num(n));
        } else if c.is_ascii_alphabetic() || c == b'_' {
            let start = i;
            while i < bytes.len() && (bytes[i].is_ascii_alphanumeric() || bytes[i] == b'_') {
                i += 1;
            }
            toks.push(Tok::Ident(src[start..i].to_owned()));
        } else if c == b'"' || c == b'\'' {
            let quote = c as char;
            let mut out = String::new();
            let mut chars = src[i + 1..].char_indices();
            let mut closed = false;
            while let Some((off, ch)) = chars.next() {
                if ch == quote {
                    i += 1 + off + 1;
                    closed = true;
                    break;
                }
                if ch == '\\' {
                    match chars.next() {
                        Some((_, '"')) => out.push('"'),
                        Some((_, '\'')) => out.push('\''),
                        Some((_, '\\')) => out.push('\\'),
                        Some((_, 'n')) => out.push('\n'),
                        Some((_, 't')) => out.push('\t'),
                        Some((_, other)) => {
                            return Err(format!("unsupported string escape '\\{other}'"))
                        }
                        None => break,
                    }
                } else {
                    out.push(ch);
                }
            }
            if !closed {
                return Err("unterminated string literal".to_owned());
            }
            toks.push(Tok::Str(out));
        } else {
            let rest = &src[i..];
            let Some(sym) = SYMBOLS.iter().find(|s| rest.starts_with(**s)) else {
                let ch = rest.chars().next().unwrap_or('?');
                return Err(format!("unexpected character '{ch}' at byte {i}"));
            };
            toks.push(Tok::Sym(sym));
            i += sym.len();
        }
    }
    Ok(toks)
}

/// Parsed sub-expression with its AST depth.
struct Parsed {
    expr: Expr,
    depth: usize,
}

fn depth_ok(depth: usize) -> Result<usize, String> {
    if depth > MAX_EXPR_DEPTH {
        Err(format!(
            "expression nesting depth exceeds cap {MAX_EXPR_DEPTH}"
        ))
    } else {
        Ok(depth)
    }
}

struct Parser {
    toks: Vec<Tok>,
    pos: usize,
    /// Current syntactic nesting (parens, calls, brackets, unary prefixes).
    nest: usize,
}

type Level = fn(&mut Parser) -> Result<Parsed, String>;

impl Parser {
    fn peek_sym(&self) -> Option<&'static str> {
        match self.toks.get(self.pos) {
            Some(Tok::Sym(s)) => Some(s),
            _ => None,
        }
    }

    fn eat(&mut self, sym: &str) -> bool {
        if self.peek_sym() == Some(sym) {
            self.pos += 1;
            true
        } else {
            false
        }
    }

    fn expect(&mut self, sym: &str) -> Result<(), String> {
        if self.eat(sym) {
            Ok(())
        } else {
            Err(format!("expected '{sym}' at token {}", self.pos))
        }
    }

    fn enter(&mut self) -> Result<(), String> {
        self.nest += 1;
        depth_ok(self.nest).map(|_| ())
    }

    fn binary(&mut self, ops: &[(&str, BinOp)], next: Level) -> Result<Parsed, String> {
        let mut lhs = next(self)?;
        'outer: loop {
            for &(sym, op) in ops {
                if self.eat(sym) {
                    let rhs = next(self)?;
                    let depth = depth_ok(1 + lhs.depth.max(rhs.depth))?;
                    lhs = Parsed {
                        expr: Expr::Bin(op, Box::new(lhs.expr), Box::new(rhs.expr)),
                        depth,
                    };
                    continue 'outer;
                }
            }
            return Ok(lhs);
        }
    }

    fn or(&mut self) -> Result<Parsed, String> {
        self.binary(&[("||", BinOp::Or)], Self::and)
    }

    fn and(&mut self) -> Result<Parsed, String> {
        self.binary(&[("&&", BinOp::And)], Self::equality)
    }

    fn equality(&mut self) -> Result<Parsed, String> {
        self.binary(&[("==", BinOp::Eq), ("!=", BinOp::Ne)], Self::comparison)
    }

    fn comparison(&mut self) -> Result<Parsed, String> {
        self.binary(
            &[
                ("<=", BinOp::Le),
                (">=", BinOp::Ge),
                ("<", BinOp::Lt),
                (">", BinOp::Gt),
            ],
            Self::coalesce,
        )
    }

    fn coalesce(&mut self) -> Result<Parsed, String> {
        self.binary(&[("??", BinOp::Coalesce)], Self::additive)
    }

    fn additive(&mut self) -> Result<Parsed, String> {
        self.binary(
            &[("+", BinOp::Add), ("-", BinOp::Sub)],
            Self::multiplicative,
        )
    }

    fn multiplicative(&mut self) -> Result<Parsed, String> {
        self.binary(&[("*", BinOp::Mul), ("/", BinOp::Div)], Self::unary)
    }

    fn unary(&mut self) -> Result<Parsed, String> {
        let wrap: Option<fn(Box<Expr>) -> Expr> = if self.eat("!") {
            Some(Expr::Not)
        } else if self.eat("-") {
            Some(Expr::Neg)
        } else {
            None
        };
        let Some(wrap) = wrap else {
            return self.primary();
        };
        self.enter()?;
        let inner = self.unary()?;
        self.nest -= 1;
        Ok(Parsed {
            expr: wrap(Box::new(inner.expr)),
            depth: depth_ok(inner.depth + 1)?,
        })
    }

    fn primary(&mut self) -> Result<Parsed, String> {
        let tok = self
            .toks
            .get(self.pos)
            .cloned()
            .ok_or_else(|| "unexpected end of expression".to_owned())?;
        self.pos += 1;
        let leaf = |v| {
            Ok(Parsed {
                expr: Expr::Lit(v),
                depth: 1,
            })
        };
        match tok {
            Tok::Num(n) => leaf(ProbeValue::Number(n)),
            Tok::Str(s) => leaf(ProbeValue::Str(s)),
            Tok::Sym("(") => {
                self.enter()?;
                let inner = self.or()?;
                self.expect(")")?;
                self.nest -= 1;
                Ok(inner)
            }
            Tok::Sym(s) => Err(format!("unexpected '{s}' in expression")),
            Tok::Ident(name) => match name.as_str() {
                "true" => leaf(ProbeValue::Bool(true)),
                "false" => leaf(ProbeValue::Bool(false)),
                "null" => leaf(ProbeValue::Null),
                _ if self.peek_sym() == Some("(") => self.call(&name),
                _ => self.path(name),
            },
        }
    }

    fn call(&mut self, name: &str) -> Result<Parsed, String> {
        let (func, arities) =
            Func::lookup(name).ok_or_else(|| format!("unknown function '{name}'"))?;
        self.expect("(")?;
        self.enter()?;
        let mut args = Vec::new();
        let mut depth = 1;
        if !self.eat(")") {
            loop {
                let arg = self.or()?;
                depth = depth.max(depth_ok(arg.depth + 1)?);
                args.push(arg.expr);
                if self.eat(")") {
                    break;
                }
                self.expect(",")?;
            }
        }
        self.nest -= 1;
        if !arities.contains(&args.len()) {
            return Err(format!(
                "{name}() takes {arities:?} argument(s), got {}",
                args.len()
            ));
        }
        Ok(Parsed {
            expr: Expr::Call(func, args),
            depth,
        })
    }

    fn path(&mut self, root: String) -> Result<Parsed, String> {
        let mut segs = vec![Seg::Key(root)];
        loop {
            if self.eat(".") {
                match self.toks.get(self.pos) {
                    Some(Tok::Ident(k)) => {
                        segs.push(Seg::Key(k.clone()));
                        self.pos += 1;
                    }
                    _ => return Err("expected a key name after '.'".to_owned()),
                }
            } else if self.eat("[") {
                match self.toks.get(self.pos) {
                    Some(Tok::Num(n)) if n.fract() == 0.0 && *n >= 0.0 && *n <= u32::MAX as f64 => {
                        segs.push(Seg::Index(*n as usize));
                    }
                    Some(Tok::Str(k)) => segs.push(Seg::Key(k.clone())),
                    _ => {
                        return Err(
                            "expected a non-negative integer or string literal inside '[...]'"
                                .to_owned(),
                        )
                    }
                }
                self.pos += 1;
                self.expect("]")?;
            } else {
                return Ok(Parsed {
                    expr: Expr::Path(segs),
                    depth: 1,
                });
            }
        }
    }
}

/// Internal evaluation value: a [`ProbeValue`] or an inspectable JSON array/object length.
enum Val {
    P(ProbeValue),
    /// A JSON array or object of the given length; `null` everywhere except `len`, `exists`,
    /// `??` (present) and truthiness (non-empty).
    Coll(usize),
}

impl Val {
    fn truthy(&self) -> bool {
        match self {
            Self::P(p) => p.is_truthy(),
            Self::Coll(n) => *n > 0,
        }
    }

    fn into_probe(self) -> ProbeValue {
        match self {
            Self::P(p) => p,
            Self::Coll(_) => ProbeValue::Null,
        }
    }

    fn num(&self) -> Option<f64> {
        match self {
            Self::P(p) => p.as_f64(),
            Self::Coll(_) => None,
        }
    }
}

fn num_val(n: f64) -> Val {
    Val::P(if n.is_finite() {
        ProbeValue::Number(n)
    } else {
        ProbeValue::Null
    })
}

fn resolve_path(data: &serde_json::Value, segs: &[Seg]) -> Result<Val, String> {
    use serde_json::Value as J;
    let mut cur = data;
    for seg in segs {
        let next = match (seg, cur) {
            (Seg::Key(k), J::Object(m)) => m.get(k),
            (Seg::Key(k), J::Array(a)) => k.parse::<usize>().ok().and_then(|i| a.get(i)),
            (Seg::Index(i), J::Array(a)) => a.get(*i),
            (Seg::Index(i), J::Object(m)) => m.get(&i.to_string()),
            _ => None,
        };
        match next {
            Some(v) => cur = v,
            None => return Ok(Val::P(ProbeValue::Null)),
        }
    }
    match cur {
        J::Null => Ok(Val::P(ProbeValue::Null)),
        J::Bool(b) => Ok(Val::P(ProbeValue::Bool(*b))),
        J::Number(n) => Ok(num_val(n.as_f64().unwrap_or(f64::NAN))),
        J::String(s) => {
            if s.len() > MAX_EXPR_STRING_BYTES {
                return Err(format!(
                    "JSON string length {} exceeds cap {MAX_EXPR_STRING_BYTES}",
                    s.len()
                ));
            }
            Ok(Val::P(ProbeValue::Str(s.clone())))
        }
        J::Array(a) => Ok(Val::Coll(a.len())),
        J::Object(m) => Ok(Val::Coll(m.len())),
    }
}

fn compare(op: BinOp, a: &ProbeValue, b: &ProbeValue) -> bool {
    use std::cmp::Ordering;
    use ProbeValue as P;
    let ord = match (a, b) {
        (P::Number(x), P::Number(y)) => x.partial_cmp(y),
        (P::Str(x), P::Str(y)) => Some(x.cmp(y)),
        (P::Bool(x), P::Bool(y)) if matches!(op, BinOp::Eq | BinOp::Ne) => Some(x.cmp(y)),
        (P::Null, P::Null) if matches!(op, BinOp::Eq | BinOp::Ne) => Some(Ordering::Equal),
        _ => None,
    };
    match op {
        BinOp::Eq => ord == Some(Ordering::Equal),
        BinOp::Ne => ord != Some(Ordering::Equal),
        BinOp::Lt => ord == Some(Ordering::Less),
        BinOp::Le => matches!(ord, Some(Ordering::Less | Ordering::Equal)),
        BinOp::Gt => ord == Some(Ordering::Greater),
        BinOp::Ge => matches!(ord, Some(Ordering::Greater | Ordering::Equal)),
        _ => false,
    }
}

fn digits_arg(v: &Val) -> Option<usize> {
    v.num().map(|d| d.round().clamp(0.0, 6.0) as usize)
}

struct Evaluator<'a> {
    data: &'a serde_json::Value,
    steps: usize,
}

impl Evaluator<'_> {
    fn step(&mut self) -> Result<(), String> {
        self.steps += 1;
        if self.steps > MAX_EXPR_STEPS {
            Err(format!(
                "expression exceeded {MAX_EXPR_STEPS} evaluation steps"
            ))
        } else {
            Ok(())
        }
    }

    fn eval(&mut self, e: &Expr) -> Result<Val, String> {
        self.step()?;
        Ok(match e {
            Expr::Lit(v) => Val::P(v.clone()),
            Expr::Path(segs) => resolve_path(self.data, segs)?,
            Expr::Not(inner) => Val::P(ProbeValue::Bool(!self.eval(inner)?.truthy())),
            Expr::Neg(inner) => match self.eval(inner)?.num() {
                Some(n) => num_val(-n),
                None => Val::P(ProbeValue::Null),
            },
            Expr::Bin(op, l, r) => self.binary(*op, l, r)?,
            Expr::Call(f, args) => self.call(*f, args)?,
        })
    }

    fn binary(&mut self, op: BinOp, l: &Expr, r: &Expr) -> Result<Val, String> {
        let lhs = self.eval(l)?;
        match op {
            BinOp::Or => {
                return Ok(Val::P(ProbeValue::Bool(
                    lhs.truthy() || self.eval(r)?.truthy(),
                )))
            }
            BinOp::And => {
                return Ok(Val::P(ProbeValue::Bool(
                    lhs.truthy() && self.eval(r)?.truthy(),
                )))
            }
            BinOp::Coalesce => {
                return if matches!(lhs, Val::P(ProbeValue::Null)) {
                    self.eval(r)
                } else {
                    Ok(lhs)
                }
            }
            _ => {}
        }
        let rhs = self.eval(r)?;
        let (a, b) = (lhs.into_probe(), rhs.into_probe());
        Ok(match op {
            BinOp::Add => match (&a, &b) {
                (ProbeValue::Str(_), _) | (_, ProbeValue::Str(_)) => {
                    let sa = a.to_display_string();
                    let sb = b.to_display_string();
                    let total = sa.len().saturating_add(sb.len());
                    if total > MAX_EXPR_STRING_BYTES {
                        return Err(format!(
                            "string concatenation length {total} exceeds cap {MAX_EXPR_STRING_BYTES}"
                        ));
                    }
                    let mut combined = String::with_capacity(total);
                    combined.push_str(&sa);
                    combined.push_str(&sb);
                    Val::P(ProbeValue::Str(combined))
                }
                _ => arith(&a, &b, |x, y| x + y),
            },
            BinOp::Sub => arith(&a, &b, |x, y| x - y),
            BinOp::Mul => arith(&a, &b, |x, y| x * y),
            BinOp::Div => arith(&a, &b, |x, y| x / y),
            _ => Val::P(ProbeValue::Bool(compare(op, &a, &b))),
        })
    }

    fn call(&mut self, f: Func, args: &[Expr]) -> Result<Val, String> {
        let mut vals = Vec::with_capacity(args.len());
        for a in args {
            vals.push(self.eval(a)?);
        }
        let null = Val::P(ProbeValue::Null);
        let n = |i: usize| vals.get(i).and_then(Val::num);
        Ok(match f {
            Func::Round => match (n(0), vals.get(1).map_or(Some(0), digits_arg)) {
                (Some(x), Some(d)) => {
                    let scale = 10f64.powi(d as i32);
                    num_val((x * scale).round() / scale)
                }
                _ => null,
            },
            Func::Fmt => {
                let formatted = match (n(0), vals.get(1).and_then(digits_arg)) {
                    (Some(x), Some(d)) => format!("{x:.d$}"),
                    _ => "-".to_owned(),
                };
                if formatted.len() > MAX_EXPR_STRING_BYTES {
                    return Err(format!(
                        "fmt() output length {} exceeds cap {MAX_EXPR_STRING_BYTES}",
                        formatted.len()
                    ));
                }
                Val::P(ProbeValue::Str(formatted))
            }
            Func::Min => match (n(0), n(1)) {
                (Some(a), Some(b)) => num_val(a.min(b)),
                _ => null,
            },
            Func::Max => match (n(0), n(1)) {
                (Some(a), Some(b)) => num_val(a.max(b)),
                _ => null,
            },
            // `max` then `min` (not `f64::clamp`, which panics when lo > hi).
            Func::Clamp => match (n(0), n(1), n(2)) {
                (Some(x), Some(lo), Some(hi)) => num_val(x.max(lo).min(hi)),
                _ => null,
            },
            Func::Abs => n(0).map_or(null, |x| num_val(x.abs())),
            Func::Len => match vals.first() {
                Some(Val::Coll(len)) => num_val(*len as f64),
                Some(Val::P(ProbeValue::Str(s))) => num_val(s.chars().count() as f64),
                Some(Val::P(ProbeValue::Null)) => num_val(0.0),
                _ => null,
            },
            Func::Exists => Val::P(ProbeValue::Bool(!matches!(
                vals.first(),
                None | Some(Val::P(ProbeValue::Null))
            ))),
        })
    }
}

fn arith(a: &ProbeValue, b: &ProbeValue, f: impl Fn(f64, f64) -> f64) -> Val {
    match (a.as_f64(), b.as_f64()) {
        (Some(x), Some(y)) => num_val(f(x, y)),
        _ => Val::P(ProbeValue::Null),
    }
}

/// Pre-parsed, step-bounded probe expression AST.
#[derive(Clone, Debug, PartialEq)]
pub struct ProbeExpr {
    source: String,
    ast: Expr,
}

impl ProbeExpr {
    /// Parse and validate an expression string within [`MAX_EXPR_LEN`] and [`MAX_EXPR_DEPTH`].
    pub fn parse(src: &str) -> Result<Self, String> {
        if src.len() > MAX_EXPR_LEN {
            return Err(format!(
                "expression length {} exceeds cap {}",
                src.len(),
                MAX_EXPR_LEN
            ));
        }
        let toks = lex(src)?;
        if toks.is_empty() {
            return Err("empty expression".to_owned());
        }
        let mut p = Parser {
            toks,
            pos: 0,
            nest: 0,
        };
        let parsed = p.or()?;
        if p.pos != p.toks.len() {
            return Err(format!("unexpected trailing input at token {}", p.pos));
        }
        Ok(Self {
            source: src.to_owned(),
            ast: parsed.expr,
        })
    }

    /// Return the original expression source text.
    #[must_use]
    pub fn source(&self) -> &str {
        &self.source
    }

    fn eval_val(&self, data: &serde_json::Value) -> Result<Val, String> {
        Evaluator { data, steps: 0 }.eval(&self.ast)
    }

    /// Evaluate the expression against a JSON document with a hard [`MAX_EXPR_STEPS`] cap.
    ///
    /// A JSON array or object result is returned as [`ProbeValue::Null`]; inspect collections
    /// with `len(...)` / `exists(...)`.
    pub fn eval(&self, data: &serde_json::Value) -> Result<ProbeValue, String> {
        self.eval_val(data).map(Val::into_probe)
    }

    /// Evaluate the expression as a boolean truthiness predicate (a non-empty JSON array or
    /// object is truthy).
    pub fn eval_bool(&self, data: &serde_json::Value) -> Result<bool, String> {
        Ok(self.eval_val(data)?.truthy())
    }
}

/// One piece of a split template string.
#[derive(Clone, Debug, PartialEq)]
enum Piece {
    Lit(String),
    Expr(ProbeExpr),
}

/// Split `template` into literal text and parsed `{{expr}}` segments.
///
/// Escapes: `\{`, `\}` and `\\` produce a literal `{`, `}` and `\`; any other backslash is kept.
/// A lone `{` or `}` is literal; `}}` outside an expression is an error.
fn split_template(template: &str) -> Result<Vec<Piece>, String> {
    if template.len() > MAX_TEMPLATE_STR_BYTES {
        return Err(format!(
            "template string length {} exceeds cap {MAX_TEMPLATE_STR_BYTES}",
            template.len()
        ));
    }
    let mut pieces = Vec::new();
    let mut lit = String::new();
    let mut segments = 0;
    let mut rest = template;
    while let Some(c) = rest.chars().next() {
        if c == '\\' {
            match rest[1..].chars().next() {
                Some(e @ ('{' | '}' | '\\')) => {
                    lit.push(e);
                    rest = &rest[2..];
                }
                _ => {
                    lit.push('\\');
                    rest = &rest[1..];
                }
            }
        } else if rest.starts_with("{{") {
            segments += 1;
            if segments > MAX_INTERP_SEGMENTS {
                return Err(format!(
                    "template has more than {MAX_INTERP_SEGMENTS} {{{{expr}}}} segments"
                ));
            }
            let body = &rest[2..];
            let end = find_close(body).ok_or_else(|| "unclosed '{{' in template".to_owned())?;
            let src = &body[..end];
            if src.trim().is_empty() {
                return Err("empty '{{}}' in template".to_owned());
            }
            let expr = ProbeExpr::parse(src).map_err(|e| format!("in '{{{{{src}}}}}': {e}"))?;
            if !lit.is_empty() {
                pieces.push(Piece::Lit(std::mem::take(&mut lit)));
            }
            pieces.push(Piece::Expr(expr));
            rest = &body[end + 2..];
        } else if rest.starts_with("}}") {
            return Err("stray '}}' in template (escape as '\\}\\}')".to_owned());
        } else {
            lit.push(c);
            rest = &rest[c.len_utf8()..];
        }
    }
    if !lit.is_empty() {
        pieces.push(Piece::Lit(lit));
    }
    Ok(pieces)
}

/// Byte offset of the first `}}` in `body` outside a quoted string literal.
fn find_close(body: &str) -> Option<usize> {
    let bytes = body.as_bytes();
    let mut quote: Option<u8> = None;
    let mut i = 0;
    while i < bytes.len() {
        let b = bytes[i];
        match quote {
            Some(q) => {
                if b == b'\\' {
                    i += 1;
                } else if b == q {
                    quote = None;
                }
            }
            None => {
                if b == b'"' || b == b'\'' {
                    quote = Some(b);
                } else if b == b'}' && bytes.get(i + 1) == Some(&b'}') {
                    return Some(i);
                }
            }
        }
        i += 1;
    }
    None
}

/// Validate all `{{expr}}` interpolations inside a template string.
pub fn validate_template_str(template: &str) -> Result<(), String> {
    split_template(template).map(|_| ())
}

fn interpolate_pieces(pieces: &[Piece], data: &serde_json::Value) -> Result<String, String> {
    let mut out = String::new();
    for piece in pieces {
        match piece {
            Piece::Lit(s) => {
                let next_len = out.len().saturating_add(s.len());
                if next_len > MAX_INTERP_OUTPUT_BYTES {
                    return Err(format!(
                        "interpolated string length {next_len} exceeds cap {MAX_INTERP_OUTPUT_BYTES}"
                    ));
                }
                out.push_str(s);
            }
            Piece::Expr(e) => {
                let s = e.eval(data)?.to_display_string();
                let next_len = out.len().saturating_add(s.len());
                if next_len > MAX_INTERP_OUTPUT_BYTES {
                    return Err(format!(
                        "interpolated string length {next_len} exceeds cap {MAX_INTERP_OUTPUT_BYTES}"
                    ));
                }
                out.push_str(&s);
            }
        }
    }
    Ok(out)
}

/// Interpolate every `{{expr}}` segment in `template` against `data` (each segment gets its own
/// [`MAX_EXPR_STEPS`] budget; `null` renders as `-`).
pub fn interpolate_template_str(
    template: &str,
    data: &serde_json::Value,
) -> Result<String, String> {
    let pieces = split_template(template)?;
    interpolate_pieces(&pieces, data)
}

/// Alert severity for a live [`ProbeRule`].
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ProbeSeverity {
    Info,
    #[default]
    Warn,
    Error,
}

impl ProbeSeverity {
    /// Canonical lowercase severity label (`"info"`, `"warn"`, `"error"`).
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Info => "info",
            Self::Warn => "warn",
            Self::Error => "error",
        }
    }

    /// Default status-bar/HUD pill color for this severity.
    #[must_use]
    pub const fn default_color(self, theme: &ThemeTokens) -> [f32; 4] {
        match self {
            Self::Info => theme.accent.0,
            Self::Warn => [0.98, 0.72, 0.28, 1.0],
            Self::Error => theme.border_urgent.0,
        }
    }
}

/// Live telemetry alert rule registered via `ControlCommand::UpsertProbe`.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ProbeRule {
    pub id: String,
    pub expr: String,
    pub label: String,
    #[serde(default)]
    pub severity: ProbeSeverity,
    #[serde(default)]
    pub color: Option<ColorRef>,
}

impl ProbeRule {
    /// Validate identifier, expression syntax, label interpolations, and optional color ref.
    pub fn compile(self) -> Result<CompiledProbe, String> {
        validate_identifier(&self.id)?;
        let expr = ProbeExpr::parse(&self.expr)?;
        let label_pieces = split_template(&self.label)?;
        if let Some(ref color) = self.color {
            color.validate()?;
        }
        Ok(CompiledProbe {
            rule: self,
            expr,
            label_pieces,
        })
    }
}

/// Pre-validated [`ProbeRule`] paired with its parsed [`ProbeExpr`] and pre-parsed label pieces.
#[derive(Clone, Debug, PartialEq)]
pub struct CompiledProbe {
    rule: ProbeRule,
    expr: ProbeExpr,
    label_pieces: Vec<Piece>,
}

/// Evaluation outcome of one [`CompiledProbe`] against an `Inspect` JSON snapshot.
#[derive(Clone, Debug, PartialEq)]
pub struct ProbeEval {
    pub active: bool,
    pub label: String,
    pub color: [f32; 4],
    pub error: Option<String>,
}

impl CompiledProbe {
    /// Access the underlying [`ProbeRule`].
    #[must_use]
    pub fn rule(&self) -> &ProbeRule {
        &self.rule
    }

    /// Evaluate the probe predicate and interpolate its display label.
    #[must_use]
    pub fn evaluate(&self, data: &serde_json::Value, theme: &ThemeTokens) -> ProbeEval {
        let color = self
            .rule
            .color
            .as_ref()
            .and_then(|c| c.resolve(theme).ok())
            .unwrap_or_else(|| self.rule.severity.default_color(theme));
        match self.expr.eval_bool(data) {
            Ok(active) => match interpolate_pieces(&self.label_pieces, data) {
                Ok(label) => ProbeEval {
                    active,
                    label,
                    color,
                    error: None,
                },
                Err(e) => ProbeEval {
                    active,
                    label: self.rule.label.clone(),
                    color,
                    error: Some(e),
                },
            },
            Err(e) => ProbeEval {
                active: false,
                label: self.rule.label.clone(),
                color,
                error: Some(e),
            },
        }
    }
}

/// Serializable status record for one registered probe (`ListProbes` / `Inspect`).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProbeStatus {
    pub id: String,
    pub active: bool,
    pub label: String,
    pub severity: ProbeSeverity,
    pub trigger_count: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub last_error: Option<String>,
}

/// Validate a template box `hit_id` (`1..=128` ASCII `[a-zA-Z0-9._:-]`).
pub fn validate_hit_id(id: &str) -> Result<(), String> {
    if id.is_empty() || id.len() > MAX_HIT_ID_LEN {
        return Err(format!(
            "hit_id length {} out of valid range 1..={}",
            id.len(),
            MAX_HIT_ID_LEN
        ));
    }
    if !id
        .bytes()
        .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-' | b':'))
    {
        return Err(format!(
            "hit_id '{id}' contains disallowed characters (expected [a-zA-Z0-9._:-])"
        ));
    }
    Ok(())
}

/// Validate a template or probe identifier (`1..=64` ASCII `[a-zA-Z0-9._-]`).
pub fn validate_identifier(id: &str) -> Result<(), String> {
    if id.is_empty() || id.len() > MAX_TEMPLATE_ID_LEN {
        return Err(format!(
            "identifier length {} out of valid range 1..={}",
            id.len(),
            MAX_TEMPLATE_ID_LEN
        ));
    }
    if !id
        .bytes()
        .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-'))
    {
        return Err(format!(
            "identifier '{id}' contains disallowed characters (expected [a-zA-Z0-9._-])"
        ));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    /// A realistic slice of Stage's `Inspect` snapshot.
    fn inspect() -> serde_json::Value {
        json!({
            "uptime_secs": 12.5,
            "total_frames": 1500,
            "fps": 24.0,
            "render_ms_p50": 6.25,
            "render_ms_p95": 41.7,
            "window_count": 3,
            "providers": { "terminal": 2, "wayland": 1 },
            "adapters": ["fleet"],
            "phases": {
                "compose": { "p50_ms": 1.5, "p95_ms": 3.25 },
                "present": { "p50_ms": 0.25, "p95_ms": 0.5 }
            },
            "gpu_passes_ms": { "world": 2.5, "hud": 0.75 },
            "shader_errors": { "wall_cells.wgsl": "line 4: expected ';'" },
            "items": [ { "name": "alpha" }, { "name": "béta" } ],
            "dmabuf_enabled": true,
            "config_error": null,
            "title": "stage"
        })
    }

    fn ev(src: &str) -> ProbeValue {
        ProbeExpr::parse(src)
            .unwrap_or_else(|e| panic!("parse '{src}': {e}"))
            .eval(&inspect())
            .unwrap_or_else(|e| panic!("eval '{src}': {e}"))
    }

    fn num(src: &str) -> f64 {
        match ev(src) {
            ProbeValue::Number(n) => n,
            other => panic!("'{src}' gave {other:?}, expected a number"),
        }
    }

    fn s(src: &str) -> String {
        match ev(src) {
            ProbeValue::Str(v) => v,
            other => panic!("'{src}' gave {other:?}, expected a string"),
        }
    }

    fn b(src: &str) -> bool {
        match ev(src) {
            ProbeValue::Bool(v) => v,
            other => panic!("'{src}' gave {other:?}, expected a bool"),
        }
    }

    fn parse_err(src: &str) -> String {
        match ProbeExpr::parse(src) {
            Ok(e) => panic!("'{src}' parsed unexpectedly: {e:?}"),
            Err(e) => e,
        }
    }

    /// Full binary tree of `+` over `1` with `levels` levels: `2^levels - 1` AST nodes.
    fn balanced(levels: u32) -> String {
        if levels <= 1 {
            "1".to_owned()
        } else {
            let sub = balanced(levels - 1);
            format!("({sub}+{sub})")
        }
    }

    #[test]
    fn literals_and_arithmetic_precedence() {
        assert_eq!(num("1 + 2 * 3"), 7.0);
        assert_eq!(num("(1 + 2) * 3"), 9.0);
        assert_eq!(num("10 - 4 - 3"), 3.0, "subtraction is left-associative");
        assert_eq!(num("8 / 2 / 2"), 2.0, "division is left-associative");
        assert_eq!(num("-2 * 3"), -6.0);
        assert_eq!(num("- -4"), 4.0);
        assert_eq!(num("1.5e3"), 1500.0);
        assert_eq!(num("2E-1"), 0.2);
        assert!(!b("!true"));
        assert!(b("!!1"));
        assert!(b("!0") && b("!null") && b("!''"));
        assert_eq!(ev("null"), ProbeValue::Null);
        assert_eq!(s(r#""a\"b\\c""#), "a\"b\\c");
        assert_eq!(s(r"'it\'s'"), "it's");
        assert_eq!(s(r#""x\ny\tz""#), "x\ny\tz");
        assert_eq!(s("'fps ' + 60"), "fps 60");
        assert_eq!(s("'v' + missing"), "v-");
        assert_eq!(s("1 + '2'"), "12");
        assert_eq!(ev("true + 1"), ProbeValue::Null);
        assert_eq!(ev("-'x'"), ProbeValue::Null);
    }

    #[test]
    fn division_by_zero_and_overflow_yield_null() {
        assert_eq!(ev("1 / 0"), ProbeValue::Null);
        assert_eq!(ev("0 / 0"), ProbeValue::Null);
        assert_eq!(ev("-(1 / 0)"), ProbeValue::Null);
        assert_eq!(ev("1e308 * 10"), ProbeValue::Null);
        assert_eq!(ev("fps / (window_count - 3)"), ProbeValue::Null);
        assert_eq!(num("fps / 2"), 12.0);
    }

    #[test]
    fn comparisons_and_equality() {
        assert!(b("fps < 30") && b("fps <= 24") && !b("fps > 24") && b("fps >= 24"));
        assert!(b("'abc' < 'abd'") && b("'b' > 'a'") && !b("'a' < 'a'"));
        assert!(b("title == 'stage'") && b("title != 'wall'"));
        assert!(b("null == null") && b("missing == null") && b("config_error == null"));
        assert!(b("dmabuf_enabled == true"));
        assert!(!b("1 == '1'"), "mixed types are never equal");
        assert!(b("1 != '1'"));
        assert!(!b("1 < '2'") && !b("true < 2"), "mixed ordering is false");
        assert!(!b("null < 1") && !b("null >= 1"));
        assert!(b("1 + 1 == 2"), "arithmetic binds tighter than equality");
        assert!(b("1 < 2 == true"), "comparison binds tighter than equality");
    }

    #[test]
    fn logic_short_circuits_and_coalesce() {
        assert!(b("true && 1") && !b("true && 0") && b("0 || 'x'") && !b("0 || ''"));
        assert!(b("fps < 30 && window_count > 2"));
        assert!(b("true || false && false"), "&& binds tighter than ||");

        // 255-node right-hand side: `false || rhs` needs 257 steps, `true || rhs` only 2.
        let heavy = balanced(8);
        assert_eq!(num(&heavy), 128.0, "255 steps fit the 256-step budget");
        assert!(b(&format!("true || {heavy}")), "|| skips its right side");
        assert!(!b(&format!("false && {heavy}")), "&& skips its right side");
        assert_eq!(
            num(&format!("1 ?? {heavy}")),
            1.0,
            "?? skips its right side"
        );
        for src in [
            format!("false || {heavy}"),
            format!("true && {heavy}"),
            format!("null ?? {heavy}"),
        ] {
            let e = ProbeExpr::parse(&src)
                .unwrap()
                .eval(&inspect())
                .unwrap_err();
            assert!(e.contains("steps"), "{src}: {e}");
        }

        assert_eq!(num("missing ?? 5"), 5.0);
        assert_eq!(num("fps ?? 5"), 24.0);
        assert_eq!(num("0 ?? 5"), 0.0, "?? only replaces null");
        assert_eq!(ev("false ?? 1"), ProbeValue::Bool(false));
        assert_eq!(num("a ?? b ?? 7"), 7.0);
        assert!(b("missing ?? 0 < 30"), "?? binds tighter than comparison");
        assert_eq!(num("missing ?? 1 + 1"), 2.0, "?? binds looser than +");
        assert_eq!(
            ev("providers ?? 3"),
            ProbeValue::Null,
            "an object is present for ?? but reads as null"
        );
    }

    #[test]
    fn json_paths_dotted_and_indexed() {
        assert_eq!(num("fps"), 24.0);
        assert_eq!(num("phases.compose.p95_ms"), 3.25);
        assert_eq!(num("providers.wayland"), 1.0);
        assert_eq!(s("items[0].name"), "alpha");
        assert_eq!(s("items[1]['name']"), "béta");
        assert_eq!(num("gpu_passes_ms[\"world\"]"), 2.5);
        assert_eq!(
            s("items['0'].name"),
            "alpha",
            "a numeric key indexes an array"
        );
        assert_eq!(
            s("shader_errors['wall_cells.wgsl']"),
            "line 4: expected ';'"
        );
        for missing in [
            "nope",
            "nope.deeper.still",
            "items[9]",
            "items[0].nope",
            "fps.x",
            "fps[0]",
            "title[0]",
            "providers[0]",
            "config_error.x",
        ] {
            assert_eq!(ev(missing), ProbeValue::Null, "{missing}");
        }
        assert_eq!(ev("providers"), ProbeValue::Null, "objects read as null");
        assert_eq!(ev("adapters"), ProbeValue::Null, "arrays read as null");
        let e = ProbeExpr::parse("shader_errors").unwrap();
        assert!(
            e.eval_bool(&inspect()).unwrap(),
            "non-empty object is truthy"
        );
        assert!(!e.eval_bool(&json!({ "shader_errors": {} })).unwrap());
    }

    #[test]
    fn builtins() {
        assert_eq!(num("round(2.5)"), 3.0);
        assert_eq!(num("round(-2.5)"), -3.0);
        assert_eq!(num("round(2.71828, 2)"), 2.72);
        assert_eq!(num("round(1.23456789, 99)"), 1.234568, "digits clamp to 6");
        assert_eq!(num("round(1234.5, -3)"), 1235.0, "digits clamp to 0");
        assert_eq!(ev("round('x')"), ProbeValue::Null);
        assert_eq!(s("fmt(2.71828, 2)"), "2.72");
        assert_eq!(s("fmt(fps, 0)"), "24");
        assert_eq!(s("fmt(1, 9)"), "1.000000");
        assert_eq!(s("fmt(missing, 2)"), "-");
        assert_eq!(s("fmt('x', 2)"), "-");
        assert_eq!(num("min(3, fps)"), 3.0);
        assert_eq!(num("max(3, fps)"), 24.0);
        assert_eq!(ev("min(3, 'a')"), ProbeValue::Null);
        assert_eq!(num("clamp(fps, 0, 10)"), 10.0);
        assert_eq!(num("clamp(-5, 0, 10)"), 0.0);
        assert_eq!(num("clamp(5, 10, 0)"), 0.0, "lo > hi never panics");
        assert_eq!(num("abs(-2.5)"), 2.5);
        assert_eq!(num("len('héllo')"), 5.0, "len counts chars, not bytes");
        assert_eq!(num("len(adapters)"), 1.0);
        assert_eq!(num("len(providers)"), 2.0);
        assert_eq!(num("len(shader_errors)"), 1.0);
        assert_eq!(num("len(items)"), 2.0);
        assert_eq!(num("len(missing)"), 0.0);
        assert_eq!(ev("len(5)"), ProbeValue::Null);
        assert!(b("exists(fps)") && b("exists(providers)") && b("exists(adapters)"));
        assert!(!b("exists(missing)") && !b("exists(config_error)"));
        assert!(b("len(shader_errors) > 0"));

        for bad in [
            "round()",
            "round(1, 2, 3)",
            "fmt(1)",
            "clamp(1, 2)",
            "len()",
        ] {
            assert!(parse_err(bad).contains("argument"), "{bad}");
        }
        assert!(parse_err("nope(1)").contains("unknown function"));
    }

    #[test]
    fn parse_errors_are_clean() {
        for bad in [
            "",
            "   ",
            "1 +",
            "(1",
            "1)",
            "1 2",
            "a.",
            "a.1",
            "a[-1]",
            "a[x]",
            "a[1.5]",
            "a['k'",
            "\"open",
            "'bad \\q'",
            "1e999",
            "a = b",
            "a & b",
            "a | b",
            "a ? b",
            "fps @ 2",
            "round(1,)",
        ] {
            parse_err(bad);
        }
    }

    #[test]
    fn expression_length_depth_and_step_bounds() {
        let at_cap = format!("1{}", " ".repeat(MAX_EXPR_LEN - 1));
        assert_eq!(
            ProbeExpr::parse(&at_cap).unwrap().source().len(),
            MAX_EXPR_LEN
        );
        let over = format!("1{}", " ".repeat(MAX_EXPR_LEN));
        assert!(parse_err(&over).contains("length"));

        let wrap =
            |open: &str, close: &str, n: usize| format!("{}1{}", open.repeat(n), close.repeat(n));
        // Nesting at exactly the cap parses; one more fails, for every nesting form.
        assert_eq!(
            num(&wrap("(", ")", MAX_EXPR_DEPTH)),
            1.0,
            "24 parens fit the cap"
        );
        assert!(parse_err(&wrap("(", ")", MAX_EXPR_DEPTH + 1)).contains("depth"));
        assert!(ProbeExpr::parse(&wrap("-", "", MAX_EXPR_DEPTH - 1)).is_ok());
        assert!(parse_err(&wrap("!", "", MAX_EXPR_DEPTH + 1)).contains("depth"));
        assert!(ProbeExpr::parse(&wrap("abs(", ")", MAX_EXPR_DEPTH - 1)).is_ok());
        assert!(parse_err(&wrap("abs(", ")", MAX_EXPR_DEPTH + 1)).contains("depth"));
        // A flat left-deep chain is as deep as it is long.
        let chain = |ops: usize| format!("1{}", "+1".repeat(ops));
        assert_eq!(num(&chain(MAX_EXPR_DEPTH - 1)), MAX_EXPR_DEPTH as f64);
        assert!(parse_err(&chain(MAX_EXPR_DEPTH)).contains("depth"));
        // Deep hostile input never overflows the stack.
        assert!(parse_err(&"(".repeat(1000)).contains("depth"));

        // A shallow (depth 9) but wide tree: 511 nodes > 256 steps.
        let wide = balanced(9);
        assert!(wide.len() <= MAX_EXPR_LEN);
        let e = ProbeExpr::parse(&wide)
            .unwrap()
            .eval(&inspect())
            .unwrap_err();
        assert!(e.contains("steps"), "{e}");
        let e = ProbeExpr::parse(&wide)
            .unwrap()
            .eval_bool(&inspect())
            .unwrap_err();
        assert!(e.contains("steps"), "{e}");
    }

    #[test]
    fn interpolation_and_escapes() {
        let d = inspect();
        let it = |t: &str| interpolate_template_str(t, &d).unwrap_or_else(|e| panic!("{t}: {e}"));
        assert_eq!(it("FPS {{fps}}"), "FPS 24");
        assert_eq!(it("{{fmt(render_ms_p95, 1)}} ms p95"), "41.7 ms p95");
        assert_eq!(it("{{ round(fps / 7, 2) }}"), "3.43");
        assert_eq!(it("plain text"), "plain text");
        assert_eq!(it(""), "");
        assert_eq!(it("{{missing}}"), "-");
        assert_eq!(it("{{dmabuf_enabled}}"), "true");
        assert_eq!(it("{{items[1].name}}!"), "béta!");
        assert_eq!(it(r"\{\{literal\}\} {{fps}}"), "{{literal}} 24");
        assert_eq!(it(r"a\\b \n"), r"a\b \n");
        assert_eq!(it("{ lone } braces"), "{ lone } braces");
        assert_eq!(
            it("{{ '}}' + 'x' }}"),
            "}}x",
            "}} inside a string does not close"
        );
        assert_eq!(it("{{fps}}}"), "24}");

        for bad in [
            "{{fps",
            "x }} y",
            "{{}}",
            "{{   }}",
            "{{ 1 + }}",
            "{{ nope(1) }}",
            "{{ '}} }}",
        ] {
            assert!(validate_template_str(bad).is_err(), "{bad}");
            assert!(interpolate_template_str(bad, &d).is_err(), "{bad}");
        }

        let at_cap = "{{1}}".repeat(MAX_INTERP_SEGMENTS);
        assert_eq!(it(&at_cap), "1".repeat(MAX_INTERP_SEGMENTS));
        let over = "{{1}}".repeat(MAX_INTERP_SEGMENTS + 1);
        assert!(validate_template_str(&over)
            .unwrap_err()
            .contains("segments"));

        let heavy = format!("{{{{{}}}}}", balanced(9));
        assert!(
            validate_template_str(&heavy).is_ok(),
            "steps are an eval bound"
        );
        assert!(interpolate_template_str(&heavy, &d)
            .unwrap_err()
            .contains("steps"));
    }

    #[test]
    fn color_refs_and_specs() {
        let theme = ThemeTokens::dark();
        let d = inspect();
        assert_eq!(
            ColorRef::Spec("$theme.accent".into())
                .resolve(&theme)
                .unwrap(),
            theme.accent.0
        );
        assert!(ColorRef::Spec("#38bdf8".into()).validate().is_ok());
        let e = ColorRef::Spec("$theme.nope".into()).validate().unwrap_err();
        assert!(e.contains("nope"), "{e}");
        for bad in ["#zzzzzz", "#fff", "38bdf8", ""] {
            assert!(ColorRef::Spec(bad.into()).validate().is_err(), "{bad}");
        }
        assert!(ColorRef::Rgba([0.0, 0.5, 1.0, 1.0]).validate().is_ok());
        assert!(ColorRef::Rgba([0.0, 1.5, 1.0, 1.0]).validate().is_err());
        assert!(ColorRef::Rgba([f32::NAN, 0.0, 0.0, 1.0])
            .validate()
            .is_err());

        let spec: ColorSpec = serde_json::from_value(json!({
            "if": "fps < 30", "then": "$theme.urgent", "else": "$theme.ok"
        }))
        .unwrap();
        assert!(spec.validate().is_ok());
        assert_eq!(spec.resolve(&theme, &d).unwrap(), theme.border_urgent.0);
        assert_eq!(
            spec.resolve(&theme, &json!({ "fps": 60 })).unwrap(),
            [0.28, 0.84, 0.48, 1.0]
        );
        let bad_cond: ColorSpec = serde_json::from_value(json!({
            "if": "fps <", "then": "#ffffff", "else": "#000000"
        }))
        .unwrap();
        assert!(bad_cond.validate().is_err());
        let bad_branch: ColorSpec = serde_json::from_value(json!({
            "if": "true", "then": "#ffffff", "else": "$theme.nope"
        }))
        .unwrap();
        assert!(bad_branch.validate().is_err());
    }

    /// Realistic perf card exercising every node kind, a conditional color, guards, and a hit id.
    fn perf_card() -> UiTemplate {
        serde_json::from_value(json!({
            "id": "perf.card-1",
            "title": "Stage {{fmt(fps, 0)}} fps",
            "anchor": "top_right",
            "offset": [10.0, 20.0],
            "root": {
                "kind": "box",
                "flow": "Column",
                "gap": 4.0,
                "padding": { "top": 4.0, "right": 4.0, "bottom": 4.0, "left": 4.0 },
                "bg": { "if": "fps < 30", "then": "$theme.urgent", "else": "$theme.surface" },
                "border": "#38bdf8",
                "border_width": 1.0,
                "radius": 6.0,
                "hit_id": "perf.toggle",
                "children": [
                    { "kind": "text", "text": "p95 {{fmt(render_ms_p95, 1)}} ms",
                      "color": "$theme.text_muted" },
                    { "kind": "spacer", "height": { "Fixed": 6.0 } },
                    { "kind": "bar", "value": "phases.compose.p95_ms", "max": "10",
                      "width": 100.0, "height": 6.0, "label": "compose" },
                    { "kind": "text", "text": "SHADER ERRORS",
                      "visible_if": "len(shader_errors) > 0" },
                    { "kind": "text", "text": "never", "visible_if": "fps > 1000" }
                ]
            }
        }))
        .expect("perf card JSON")
    }

    fn texts(dl: &UiDrawList) -> Vec<&str> {
        dl.texts.iter().map(|t| t.text.as_str()).collect()
    }

    #[test]
    fn template_renders_every_node_kind() {
        let theme = ThemeTokens::dark();
        let t = perf_card();
        t.validate().expect("valid template");
        let (rect, dl) = t
            .render(&inspect(), (800.0, 600.0), &theme)
            .unwrap()
            .expect("visible");
        validate_draw_list(&dl).unwrap();
        assert_eq!((rect[2], rect[3]), dl.size);
        assert!(rect[2] > 0.0 && rect[3] > 0.0);
        assert_eq!(
            texts(&dl),
            vec!["Stage 24 fps", "p95 41.7 ms", "compose", "SHADER ERRORS"],
            "title, text, bar label, guarded text; the fps>1000 child is hidden"
        );

        // Title card frame + divider, then the root box with the conditional (urgent) bg.
        assert_eq!(dl.rects[0].rect, [0.0, 0.0, rect[2], rect[3]]);
        assert_eq!(dl.rects[0].fill, theme.bg_panel.0);
        let root_box = dl
            .rects
            .iter()
            .find(|r| r.fill == theme.border_urgent.0)
            .expect("fps < 30 selects the urgent bg");
        assert_eq!(root_box.border_width, 1.0);
        assert!(root_box.border[2] > 0.9, "border #38bdf8");
        let muted = dl.texts.iter().find(|t| t.text.starts_with("p95")).unwrap();
        assert_eq!(muted.color, theme.text_muted.0);

        // Bar track 100 wide, fill 3.25 / 10 of it, both left-aligned on the same row.
        let track = dl
            .rects
            .iter()
            .find(|r| r.fill == theme.bg_raised.0 && (r.rect[2] - 100.0).abs() < 1e-3)
            .expect("bar track");
        let fill = dl
            .rects
            .iter()
            .find(|r| r.fill == theme.accent.0)
            .expect("bar fill");
        assert!((fill.rect[2] - 32.5).abs() < 1e-3, "{:?}", fill.rect);
        assert_eq!((fill.rect[0], fill.rect[1]), (track.rect[0], track.rect[1]));
        assert!(fill.z > track.z);
        let label = dl.texts.iter().find(|t| t.text == "compose").unwrap();
        assert!(
            label.pos[0] >= track.rect[0] + 100.0,
            "label right of the track"
        );

        // Hit box covers the root box and hit-tests from its center.
        assert_eq!(dl.hit_boxes.len(), 1);
        assert_eq!(dl.hit_boxes[0].rect, root_box.rect);
        let [hx, hy, hw, hh] = dl.hit_boxes[0].rect;
        assert_eq!(
            dl.hit_test(hx + hw * 0.5, hy + hh * 0.5),
            Some("perf.toggle")
        );

        // Column children stack without vertical overlap, in order, inside the card.
        let ys: Vec<(f32, f32)> = dl.texts.iter().map(|t| (t.pos[1], t.font_px)).collect();
        for pair in ys.windows(2) {
            assert!(pair[1].0 >= pair[0].0 + pair[0].1, "overlap: {ys:?}");
        }
        for t in &dl.texts {
            assert!(t.pos[0] >= 0.0 && t.pos[1] >= 0.0 && t.pos[1] < rect[3]);
            assert!(t.max_width.unwrap() <= rect[2] - t.pos[0] + 1e-3);
        }

        // Healthy data flips the bg and hides the guarded child.
        let mut healthy = inspect();
        healthy["fps"] = json!(60.0);
        healthy["shader_errors"] = json!({});
        let (_, dl) = t.render(&healthy, (800.0, 600.0), &theme).unwrap().unwrap();
        assert!(dl
            .rects
            .iter()
            .any(|r| r.fill == theme.bg_panel.0 && r.z > 0.5));
        assert!(!dl.rects.iter().any(|r| r.fill == theme.border_urgent.0));
        assert!(!texts(&dl).contains(&"SHADER ERRORS"));
        assert!(texts(&dl).contains(&"Stage 60 fps"));
    }

    #[test]
    fn right_aligned_text_hugs_the_row_end() {
        let t: UiTemplate = serde_json::from_value(json!({
            "id": "row",
            "width": { "Fixed": 300.0 },
            "root": {
                "kind": "box", "flow": "Row", "width": { "Fill": { "weight": 1.0 } },
                "children": [
                    { "kind": "text", "text": "fps" },
                    { "kind": "text", "text": "{{fps}}", "align_right": true }
                ]
            }
        }))
        .unwrap();
        t.validate().unwrap();
        let theme = ThemeTokens::dark();
        let (rect, dl) = t
            .render(&inspect(), (800.0, 600.0), &theme)
            .unwrap()
            .unwrap();
        assert_eq!(rect[2], 300.0);
        let v = dl.texts.iter().find(|t| t.text == "24").unwrap();
        let w = approx_text_width("24", theme.font_px);
        assert!((v.pos[0] + w - 300.0).abs() < 1e-3, "{:?}", v.pos);
        assert_eq!(dl.texts[0].pos[0], 0.0);
    }

    #[test]
    fn anchors_place_and_clamp_the_card() {
        let theme = ThemeTokens::dark();
        let mut t: UiTemplate = serde_json::from_value(json!({
            "id": "a",
            "offset": [10.0, 20.0],
            "root": { "kind": "spacer", "width": { "Fixed": 100.0 }, "height": { "Fixed": 50.0 } }
        }))
        .unwrap();
        let out = (800.0, 600.0);
        for (anchor, expect) in [
            (TemplateAnchor::TopLeft, [10.0, 20.0]),
            (TemplateAnchor::TopRight, [690.0, 20.0]),
            (TemplateAnchor::BottomLeft, [10.0, 530.0]),
            (TemplateAnchor::BottomRight, [690.0, 530.0]),
            (TemplateAnchor::Center, [360.0, 295.0]),
        ] {
            t.anchor = anchor;
            let (rect, dl) = t.render(&json!({}), out, &theme).unwrap().unwrap();
            assert_eq!(rect, [expect[0], expect[1], 100.0, 50.0], "{anchor:?}");
            assert!(dl.rects.is_empty() && dl.texts.is_empty());
        }

        // Offsets pushing the card off screen are clamped inside the output.
        for (anchor, offset) in [
            (TemplateAnchor::TopLeft, [5000.0, -5000.0]),
            (TemplateAnchor::BottomRight, [-5000.0, 5000.0]),
            (TemplateAnchor::Center, [9e9, 9e9]),
        ] {
            t.anchor = anchor;
            t.offset = offset;
            let (r, _) = t.render(&json!({}), out, &theme).unwrap().unwrap();
            assert!(r[0] >= 0.0 && r[0] + r[2] <= out.0, "{anchor:?} {r:?}");
            assert!(r[1] >= 0.0 && r[1] + r[3] <= out.1, "{anchor:?} {r:?}");
        }

        // A card larger than the output is clamped to it.
        t.offset = [0.0, 0.0];
        t.anchor = TemplateAnchor::TopLeft;
        let (r, dl) = t.render(&json!({}), (60.0, 30.0), &theme).unwrap().unwrap();
        assert_eq!(r, [0.0, 0.0, 60.0, 30.0]);
        assert_eq!(dl.size, (60.0, 30.0));
    }

    #[test]
    fn visibility_and_degenerate_outputs() {
        let theme = ThemeTokens::dark();
        let mut t = perf_card();
        assert!(t.is_visible(&inspect()));
        t.visible_if = Some("fps < 10".into());
        assert!(!t.is_visible(&inspect()));
        assert_eq!(t.render(&inspect(), (800.0, 600.0), &theme).unwrap(), None);
        t.visible_if = Some("fps <".into());
        assert!(!t.is_visible(&inspect()), "a broken guard hides the card");
        t.visible_if = None;
        for out in [
            (0.0, 600.0),
            (800.0, -1.0),
            (f32::NAN, 600.0),
            (800.0, f32::INFINITY),
        ] {
            assert_eq!(t.render(&inspect(), out, &theme).unwrap(), None, "{out:?}");
        }
        // A root hidden by its guard with no title leaves nothing to draw.
        let hidden: UiTemplate = serde_json::from_value(json!({
            "id": "h", "root": { "kind": "text", "text": "x", "visible_if": "false" }
        }))
        .unwrap();
        assert_eq!(
            hidden.render(&json!({}), (800.0, 600.0), &theme).unwrap(),
            None
        );
    }

    #[test]
    fn template_validation_rejects_bad_input() {
        let ok = perf_card();
        ok.validate().unwrap();
        let bad = |f: &dyn Fn(&mut UiTemplate), why: &str| {
            let mut t = perf_card();
            f(&mut t);
            assert!(t.validate().is_err(), "accepted: {why}");
        };
        bad(&|t| t.id = String::new(), "empty id");
        bad(&|t| t.id = "has space".into(), "id with a space");
        bad(&|t| t.id = "x".repeat(MAX_TEMPLATE_ID_LEN + 1), "long id");
        bad(&|t| t.offset = [f32::NAN, 0.0], "NaN offset");
        bad(&|t| t.max_width = Some(-1.0), "negative max_width");
        bad(
            &|t| t.max_height = Some(f32::INFINITY),
            "infinite max_height",
        );
        bad(&|t| t.width = Size::Fixed(f32::NAN), "NaN width");
        bad(&|t| t.visible_if = Some("fps <".into()), "bad visible_if");
        bad(&|t| t.title = Some("{{fps".into()), "unclosed title");
        let with_root = |root: serde_json::Value| -> UiTemplate {
            serde_json::from_value(json!({ "id": "x", "root": root })).unwrap()
        };
        for (root, why) in [
            (json!({ "kind": "box", "gap": -1.0 }), "negative gap"),
            (json!({ "kind": "box", "radius": -2.0 }), "negative radius"),
            (
                json!({ "kind": "box", "border_width": -1.0 }),
                "negative border",
            ),
            (
                json!({ "kind": "box", "padding": { "top": -1.0, "right": 0.0, "bottom": 0.0, "left": 0.0 } }),
                "negative padding",
            ),
            (
                json!({ "kind": "box", "bg": "$theme.nope" }),
                "unknown theme token",
            ),
            (json!({ "kind": "box", "border": "#12345" }), "invalid hex"),
            (json!({ "kind": "box", "hit_id": "bad id" }), "bad hit_id"),
            (json!({ "kind": "box", "visible_if": "(" }), "bad box guard"),
            (
                json!({ "kind": "text", "text": "{{ }}" }),
                "empty interpolation",
            ),
            (json!({ "kind": "text", "text": "a }} b" }), "stray }}"),
            (
                json!({ "kind": "text", "text": "x", "font_px": 0.0 }),
                "zero font_px",
            ),
            (
                json!({ "kind": "text", "text": "x", "max_width": -1.0 }),
                "negative max_width",
            ),
            (
                json!({ "kind": "text", "text": "x", "color": { "if": "1 +", "then": "#ffffff", "else": "#000000" } }),
                "bad color condition",
            ),
            (
                json!({ "kind": "bar", "value": "fps +", "max": "1" }),
                "bad bar value",
            ),
            (
                json!({ "kind": "bar", "value": "1", "max": "" }),
                "empty bar max",
            ),
            (
                json!({ "kind": "bar", "value": "1", "max": "1", "label": "{{" }),
                "bad bar label",
            ),
            (
                json!({ "kind": "bar", "value": "1", "max": "1", "height": -3.0 }),
                "negative bar height",
            ),
            (
                json!({ "kind": "spacer", "width": { "Rel": -0.5 } }),
                "negative spacer",
            ),
        ] {
            assert!(with_root(root).validate().is_err(), "accepted: {why}");
        }
        assert!(
            serde_json::from_value::<UiTemplate>(json!({
                "id": "x", "root": { "kind": "spacer" }, "surprise": 1
            }))
            .is_err(),
            "unknown top-level fields are rejected"
        );
    }

    fn spacer() -> TemplateNode {
        TemplateNode::Spacer {
            width: Size::Fixed(1.0),
            height: Size::Fixed(1.0),
        }
    }

    fn column(children: Vec<TemplateNode>) -> TemplateNode {
        serde_json::from_value::<TemplateNode>(json!({ "kind": "box", "flow": "Column" }))
            .map(|mut n| {
                if let TemplateNode::Box { children: c, .. } = &mut n {
                    *c = children;
                }
                n
            })
            .unwrap()
    }

    fn template(root: TemplateNode) -> UiTemplate {
        UiTemplate {
            id: "bounds".into(),
            title: None,
            anchor: TemplateAnchor::TopLeft,
            offset: [0.0, 0.0],
            width: Size::Fit,
            height: Size::Fit,
            max_width: None,
            max_height: None,
            visible_if: None,
            root,
        }
    }

    #[test]
    fn node_count_and_depth_bounds() {
        let theme = ThemeTokens::dark();
        let out = (16_000.0, 16_000.0);
        // Root box + 255 spacers = 256 nodes fits; one more spacer does not.
        let at_cap = template(column(vec![spacer(); MAX_TEMPLATE_NODES - 1]));
        at_cap.validate().unwrap();
        assert!(at_cap.render(&json!({}), out, &theme).unwrap().is_some());
        let over = template(column(vec![spacer(); MAX_TEMPLATE_NODES]));
        assert!(over.validate().unwrap_err().contains("count"));
        assert!(
            over.render(&json!({}), out, &theme).is_err(),
            "render enforces the cap on unvalidated templates too"
        );

        let nested = |levels: usize| {
            let mut n = spacer();
            for _ in 1..levels {
                n = column(vec![n]);
            }
            template(n)
        };
        let deep_ok = nested(MAX_TEMPLATE_DEPTH);
        deep_ok.validate().unwrap();
        assert!(deep_ok.render(&json!({}), out, &theme).unwrap().is_some());
        let too_deep = nested(MAX_TEMPLATE_DEPTH + 1);
        assert!(too_deep.validate().unwrap_err().contains("depth"));
        assert!(too_deep.render(&json!({}), out, &theme).is_err());
    }

    #[test]
    fn render_surfaces_eval_errors_and_never_emits_nan() {
        let theme = ThemeTokens::dark();
        let heavy: UiTemplate = serde_json::from_value(json!({
            "id": "heavy",
            "root": { "kind": "text", "text": format!("{{{{{}}}}}", balanced(9)) }
        }))
        .unwrap();
        heavy.validate().unwrap();
        assert!(heavy
            .render(&inspect(), (800.0, 600.0), &theme)
            .unwrap_err()
            .contains("steps"));

        // Hostile numbers: zero / negative / non-numeric bar inputs give an empty fill.
        for (value, max) in [("1", "0"), ("-5", "10"), ("'x'", "10"), ("1e308*10", "1")] {
            let t: UiTemplate = serde_json::from_value(json!({
                "id": "bar",
                "root": { "kind": "bar", "value": value, "max": max }
            }))
            .unwrap();
            t.validate().unwrap();
            let (_, dl) = t
                .render(&inspect(), (800.0, 600.0), &theme)
                .unwrap()
                .unwrap();
            assert_eq!(dl.rects.len(), 1, "track only for {value}/{max}");
        }
        let full: UiTemplate = serde_json::from_value(json!({
            "id": "bar", "root": { "kind": "bar", "value": "50", "max": "10" }
        }))
        .unwrap();
        let (_, dl) = full
            .render(&inspect(), (800.0, 600.0), &theme)
            .unwrap()
            .unwrap();
        assert_eq!(
            dl.rects[1].rect[2], dl.rects[0].rect[2],
            "ratio clamps to 1"
        );

        // Unvalidated hostile geometry still yields a valid (clamped) draw list.
        let wild: UiTemplate = serde_json::from_value(json!({
            "id": "wild",
            "root": { "kind": "box", "gap": -5.0, "radius": 1e30, "border_width": -1.0,
                      "bg": "#ffffff", "width": { "Fixed": 1e30 }, "height": { "Fixed": 40.0 },
                      "children": [ { "kind": "text", "text": "x", "max_width": -4.0 } ] }
        }))
        .unwrap();
        let (r, dl) = wild
            .render(&json!({}), (800.0, 600.0), &theme)
            .unwrap()
            .unwrap();
        assert_eq!(r[2], 800.0);
        validate_draw_list(&dl).unwrap();
    }

    #[test]
    fn probe_rules_compile_and_evaluate_against_inspect() {
        let theme = ThemeTokens::dark();
        let d = inspect();
        let low_fps: ProbeRule = serde_json::from_value(json!({
            "id": "low-fps",
            "expr": "fps < 30 && total_frames > 100",
            "label": "FPS {{fmt(fps, 0)}} (p95 {{fmt(render_ms_p95, 1)}} ms)"
        }))
        .unwrap();
        let p = low_fps.compile().unwrap();
        assert_eq!(p.rule().severity, ProbeSeverity::Warn);
        let e = p.evaluate(&d, &theme);
        assert_eq!(
            e,
            ProbeEval {
                active: true,
                label: "FPS 24 (p95 41.7 ms)".into(),
                color: ProbeSeverity::Warn.default_color(&theme),
                error: None,
            }
        );
        let mut healthy = d.clone();
        healthy["fps"] = json!(120);
        assert!(!p.evaluate(&healthy, &theme).active);

        let shader = ProbeRule {
            id: "shader.errors".into(),
            expr: "len(shader_errors) > 0".into(),
            label: "{{len(shader_errors)}} shader error(s)".into(),
            severity: ProbeSeverity::Error,
            color: Some(ColorRef::Spec("#ff0000".into())),
        }
        .compile()
        .unwrap();
        let e = shader.evaluate(&d, &theme);
        assert!(e.active);
        assert_eq!(e.label, "1 shader error(s)");
        assert_eq!(e.color, [1.0, 0.0, 0.0, 1.0]);

        let wayland = ProbeRule {
            id: "no-wayland".into(),
            expr: "(providers.wayland ?? 0) == 0".into(),
            label: "no wayland clients".into(),
            severity: ProbeSeverity::Info,
            color: None,
        }
        .compile()
        .unwrap();
        assert!(!wayland.evaluate(&d, &theme).active);
        let e = wayland.evaluate(&json!({}), &theme);
        assert!(e.active);
        assert_eq!(e.color, theme.accent.0);

        let rule = |id: &str, expr: &str, label: &str, color: Option<&str>| ProbeRule {
            id: id.into(),
            expr: expr.into(),
            label: label.into(),
            severity: ProbeSeverity::Warn,
            color: color.map(|c| ColorRef::Spec(c.into())),
        };
        assert!(rule("bad id", "true", "x", None).compile().is_err());
        assert!(rule("ok", "fps <", "x", None).compile().is_err());
        assert!(rule("ok", "true", "{{fps", None).compile().is_err());
        assert!(rule("ok", "true", "x", Some("$theme.nope"))
            .compile()
            .is_err());

        // A step-cap overrun is reported, not panicked, and the probe reads inactive.
        let runaway = rule("runaway", &balanced(9), "x", None).compile().unwrap();
        let e = runaway.evaluate(&d, &theme);
        assert!(!e.active);
        assert!(e.error.unwrap().contains("steps"));
        // A label overrun keeps the predicate result and reports the error.
        let bad_label = rule("lbl", "true", &format!("{{{{{}}}}}", balanced(9)), None)
            .compile()
            .unwrap();
        let e = bad_label.evaluate(&d, &theme);
        assert!(e.active && e.error.is_some());
    }

    #[test]
    fn identifiers() {
        for ok in [
            "a",
            "perf.card-1",
            "A_b.C-9",
            &"x".repeat(MAX_TEMPLATE_ID_LEN),
        ] {
            validate_identifier(ok).unwrap();
        }
        for bad in [
            "",
            "a b",
            "a/b",
            "é",
            "a\n",
            &"x".repeat(MAX_TEMPLATE_ID_LEN + 1),
        ] {
            assert!(validate_identifier(bad).is_err(), "{bad:?}");
        }
    }

    #[test]
    fn string_allocation_bombs_are_rejected() {
        // Depth-6 balanced `+` amplification over a 256-byte JSON string -> 16 KiB > 4 KiB cap.
        fn concat_tree(depth: usize) -> String {
            if depth == 0 {
                "s".to_owned()
            } else {
                format!("({}+{})", concat_tree(depth - 1), concat_tree(depth - 1))
            }
        }
        let expr = ProbeExpr::parse(&concat_tree(6)).unwrap();
        let data = json!({ "s": "a".repeat(256) });
        assert!(expr.eval(&data).unwrap_err().contains("cap"));

        // Oversize literal template string and oversize interpolated output rejected.
        let huge = "x".repeat(MAX_TEMPLATE_STR_BYTES + 1);
        assert!(validate_template_str(&huge).is_err());
        let big_interp = "{{s}}{{s}}";
        let big_data = json!({ "s": "a".repeat(MAX_INTERP_OUTPUT_BYTES / 2 + 1) });
        assert!(interpolate_template_str(big_interp, &big_data).is_err());

        // Oversize JSON string field rejected.
        let huge_field = json!({ "s": "a".repeat(MAX_EXPR_STRING_BYTES + 1) });
        assert!(ProbeExpr::parse("s").unwrap().eval(&huge_field).is_err());
    }

    #[test]
    fn hit_id_allows_colon_and_unknown_node_fields_are_rejected() {
        validate_hit_id("close_template:card-1").unwrap();
        assert!(validate_hit_id("bad id").is_err());
        assert!(validate_hit_id(&"a".repeat(MAX_HIT_ID_LEN + 1)).is_err());

        let bad_node: Result<TemplateNode, _> = serde_json::from_value(json!({
            "kind": "text",
            "text": "hi",
            "visibleIf": "false"
        }));
        assert!(bad_node.is_err(), "unknown field must be rejected");
    }

    #[test]
    fn unvalidated_nan_offset_title_bar_clipping_and_overlay_z() {
        let theme = ThemeTokens::dark();
        let data = inspect();
        let tpl: UiTemplate = serde_json::from_value(json!({
            "id": "card",
            "title": "A very long title that should clip cleanly inside the card bounds",
            "max_width": 160.0,
            "root": {
                "kind": "box",
                "flow": "Overlay",
                "children": [
                    {
                        "kind": "box",
                        "children": [
                            { "kind": "bar", "value": "50", "max": "100", "width": 100.0, "label": "very long bar label" }
                        ]
                    },
                    {
                        "kind": "box",
                        "bg": "$theme.accent",
                        "hit_id": "close_template:card"
                    }
                ]
            }
        }))
        .unwrap();
        tpl.validate().unwrap();
        let mut unvalidated = tpl.clone();
        unvalidated.offset = [f32::NAN, f32::INFINITY];
        let (rect, dl) = unvalidated
            .render(&data, (800.0, 600.0), &theme)
            .unwrap()
            .unwrap();
        assert!(rect.iter().all(|v| v.is_finite()), "rect={rect:?}");
        // Title text is clipped strictly inside the card's left+right padding.
        let title_run = dl
            .texts
            .iter()
            .find(|t| t.text.starts_with("A very long title"))
            .unwrap();
        let title_mw = title_run.max_width.expect("title max_width");
        assert!(
            title_mw <= rect[2] - 2.0 * theme.spacing + 1e-3,
            "title max_width {title_mw} exceeds inner card width {}",
            rect[2] - 2.0 * theme.spacing
        );
        // Later overlay sibling renders with strictly higher z than earlier deeper child.
        let accent_rect = dl.rects.iter().find(|r| r.fill == theme.accent.0).unwrap();
        let bar_rect = dl
            .rects
            .iter()
            .find(|r| r.fill == theme.bg_raised.0)
            .unwrap();
        assert!(
            accent_rect.z > bar_rect.z,
            "overlay sibling z ({}) must exceed earlier deeper child z ({})",
            accent_rect.z,
            bar_rect.z
        );
    }
}
