//! Declarative template schema types, color references/conditionals, identifier validation,
//! and structural bounds checking.

use serde::{Deserialize, Serialize};

use super::expr_eval::ProbeExpr;
use super::probe::validate_template_str;
use crate::layout::{Align, Edges, Flow, Size};
use crate::plugin_wire::{MAX_PLUGIN_FONT_PX, MIN_PLUGIN_FONT_PX};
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
/// [`interpolate_template_str`](super::interpolate_template_str).
pub const MAX_TEMPLATE_STR_BYTES: usize = 4_096;
/// Maximum interpolated output byte length produced by
/// [`interpolate_template_str`](super::interpolate_template_str).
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

pub(super) fn eval_guard(guard: Option<&str>, data: &serde_json::Value) -> Result<bool, String> {
    match guard {
        None => Ok(true),
        Some(src) => ProbeExpr::parse(src)?.eval_bool(data),
    }
}

/// Count and depth budget shared by [`UiTemplate::validate`] and [`UiTemplate::render`].
#[derive(Default)]
pub(super) struct NodeBudget {
    count: usize,
}

impl NodeBudget {
    pub(super) fn enter(&mut self, depth: usize) -> Result<(), String> {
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
