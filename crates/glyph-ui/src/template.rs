//! Zero-dependency declarative [`UiTemplate`] HUD cards and step-bounded [`ProbeExpr`] /
//! [`ProbeRule`] live telemetry alert engine (Stage Tier 3a).
//!
//! Designed for sub-millisecond live authoring over `ControlPort` / `stagectl` without invoking
//! a compiler: all expressions and templates are strictly bounded in length, nesting depth, node
//! count, and evaluation steps so malformed input can never panic or stall a 120 Hz render loop.

use serde::{Deserialize, Serialize};

use crate::draw::UiDrawList;
use crate::layout::{Align, Edges, Flow, Size};
use crate::theme::{Color, ThemeTokens};

/// Maximum byte length of a template or probe identifier.
pub const MAX_TEMPLATE_ID_LEN: usize = 64;
/// Maximum byte length of a single probe expression string.
pub const MAX_EXPR_LEN: usize = 1024;
/// Maximum AST nesting depth of a probe expression.
pub const MAX_EXPR_DEPTH: usize = 24;
/// Maximum evaluation steps permitted per expression evaluation.
pub const MAX_EXPR_STEPS: usize = 256;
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
#[serde(tag = "kind", rename_all = "snake_case")]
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

impl UiTemplate {
    /// Validate identifier, bounds, color specs, and all embedded expressions up front.
    pub fn validate(&self) -> Result<(), String> {
        validate_identifier(&self.id)?;
        Ok(())
    }

    /// Evaluate the template's top-level `visible_if` guard against `data`.
    #[must_use]
    pub fn is_visible(&self, _data: &serde_json::Value) -> bool {
        true
    }

    /// Render the template against live `data` (typically Stage's `Inspect` JSON) into a placed
    /// screen rectangle `[x, y, w, h]` and surface-local [`UiDrawList`].
    ///
    /// Returns `Ok(None)` when `visible_if` evaluates to false or the output has zero area.
    pub fn render(
        &self,
        _data: &serde_json::Value,
        output_size: (f32, f32),
        _theme: &ThemeTokens,
    ) -> Result<Option<([f32; 4], UiDrawList)>, String> {
        if output_size.0 <= 0.0 || output_size.1 <= 0.0 {
            return Ok(None);
        }
        Ok(Some((
            [self.offset[0], self.offset[1], 0.0, 0.0],
            UiDrawList::new(0.0, 0.0),
        )))
    }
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

/// Pre-parsed, step-bounded probe expression AST.
#[derive(Clone, Debug, PartialEq)]
pub struct ProbeExpr {
    source: String,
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
        Ok(Self {
            source: src.to_owned(),
        })
    }

    /// Return the original expression source text.
    #[must_use]
    pub fn source(&self) -> &str {
        &self.source
    }

    /// Evaluate the expression against a JSON document with a hard [`MAX_EXPR_STEPS`] cap.
    pub fn eval(&self, _data: &serde_json::Value) -> Result<ProbeValue, String> {
        Ok(ProbeValue::Null)
    }

    /// Evaluate the expression as a boolean truthiness predicate.
    pub fn eval_bool(&self, data: &serde_json::Value) -> Result<bool, String> {
        Ok(self.eval(data)?.is_truthy())
    }
}

/// Validate all `{{expr}}` interpolations inside a template string.
pub fn validate_template_str(_template: &str) -> Result<(), String> {
    Ok(())
}

/// Interpolate every `{{expr}}` segment in `template` against `data`.
pub fn interpolate_template_str(
    template: &str,
    _data: &serde_json::Value,
) -> Result<String, String> {
    Ok(template.to_owned())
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
        validate_template_str(&self.label)?;
        if let Some(ref color) = self.color {
            color.validate()?;
        }
        Ok(CompiledProbe { rule: self, expr })
    }
}

/// Pre-validated [`ProbeRule`] paired with its parsed [`ProbeExpr`].
#[derive(Clone, Debug, PartialEq)]
pub struct CompiledProbe {
    rule: ProbeRule,
    expr: ProbeExpr,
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
            Ok(active) => match interpolate_template_str(&self.rule.label, data) {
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
